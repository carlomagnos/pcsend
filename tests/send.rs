mod common;
use common::*;
use serde_json::Value;

fn names(pc: &Pc) -> Vec<String> {
    let mut all: Vec<String> = std::fs::read_dir(pc.inbox()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    all.retain(|n| n != ".pcsend");
    all.sort();
    all
}

fn text(pc: &Pc, rel: &str) -> String {
    std::fs::read_to_string(pc.inbox().join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
}

#[test]
fn files_and_folders_arrive() {
    let (a, b) = two();
    a.write("photo.jpg", "a photo");
    a.write("code/src/main.rs", "fn main() {}");
    a.write("code/copy.rs", "fn main() {}");
    a.write("code/zero", "");
    a.write("code/big.bin", noise(3, 3_000_000));
    std::fs::create_dir_all(a.at("code/empty/inner")).unwrap();
    let v = a.send(&["photo.jpg", "code", "laptop"]).ok();
    assert_eq!(v["files"], 5, "{v}");
    assert_eq!(names(&b), ["code", "photo.jpg"]);
    assert_eq!(files(&b.inbox().join("code")), files(&a.at("code")));
    assert!(b.inbox().join("code/empty/inner").is_dir());
    assert_eq!(v["saved"][0]["path"], b.inbox().join("photo.jpg").display().to_string());
    // Sending works in both directions.
    b.write("reply.txt", "thanks");
    b.send(&["reply.txt", "desktop"]).ok();
    assert_eq!(text(&a, "reply.txt"), "thanks");
}

#[test]
fn nothing_in_the_inbox_is_replaced() {
    let (a, b) = two();
    a.write("note.txt", "one");
    a.write("dir/a.txt", "one");
    a.write("dir/large.bin", noise(1, 2_000_000));
    a.send(&["note.txt", "dir", "laptop"]).ok();
    // The same again is not stored twice.
    let v = a.send(&["note.txt", "dir", "laptop"]).ok();
    assert!(v["saved"].as_array().unwrap().iter().all(|s| s["already_there"] == true), "{v}");
    assert!(v["bytes_sent"].as_u64().unwrap() < 2000);
    assert_eq!(names(&b), ["dir", "note.txt"]);
    // A new version gets a new name, and only what is new is sent.
    a.write("note.txt", "two");
    a.write("dir/a.txt", "two");
    let v = a.send(&["note.txt", "dir", "laptop"]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < 5000, "{v}");
    assert_eq!(names(&b), ["dir", "dir (2)", "note (2).txt", "note.txt"]);
    assert_eq!((text(&b, "note.txt"), text(&b, "note (2).txt")), ("one".into(), "two".into()));
    assert_eq!((text(&b, "dir/a.txt"), text(&b, "dir (2)/a.txt")), ("one".into(), "two".into()));
    assert_eq!(std::fs::read(b.inbox().join("dir (2)/large.bin")).unwrap(), noise(1, 2_000_000));
    // Two files with the same name from different folders.
    a.write("x/same.txt", "x");
    a.write("y/same.txt", "y");
    a.send(&["x/same.txt", "y/same.txt", "laptop"]).ok();
    assert_eq!((text(&b, "same.txt"), text(&b, "same (2).txt")), ("x".into(), "y".into()));
}

#[test]
fn risky_things_stay_behind() {
    let (a, b) = two();
    a.write("app/.env", "KEY=1");
    a.write("app/main.rs", "1");
    std::fs::create_dir_all(a.at("app/.git/hooks")).unwrap();
    a.write("app/.git/hooks/post-checkout", "danger");
    let v = a.send(&["app", "laptop"]).ok();
    assert_eq!(v["skipped"].as_array().unwrap().len(), 2, "{v}");
    assert!(!b.inbox().join("app/.git").exists() && !b.inbox().join("app/.env").exists());
    a.send(&["app", "laptop", "--include-secrets"]).ok();
    assert_eq!(text(&b, "app (2)/.env"), "KEY=1");
    // Naming a file is clear enough.
    a.send(&["app/.env", "laptop"]).ok();
    assert_eq!(text(&b, ".env"), "KEY=1");
}

#[test]
fn problems_have_clear_answers() {
    let (a, mut b) = two();
    a.write("a.txt", "1");
    assert_eq!(a.send(&["missing.txt", "laptop"]).code(5)["error"], "source");
    assert_eq!(a.send(&["a.txt", "nobody"]).code(4)["error"], "not_paired");
    a.send(&["a.txt"]).code(2);
    let devices = |pc: &Pc| -> Value { pc.run_in(&pc.root(), &["devices"]).ok()["devices"][0].clone() };
    assert_eq!((&devices(&a)["name"], &devices(&a)["online"]), (&"laptop".into(), &true.into()));
    b.kill();
    assert_eq!(devices(&a)["online"], false);
    a.send(&["a.txt", "laptop"]).code(3);
}

#[test]
fn interrupted_send_continues() {
    let (a, mut b) = two();
    const SIZE: usize = 250_000_000;
    let content = noise(2, SIZE);
    a.write("big.bin", &content);
    let mut child = a.command(&a.root(), &["send", "big.bin", "laptop"]).stderr(std::process::Stdio::null()).spawn().unwrap();
    let staging = b.inbox().join(".pcsend/staging");
    let size =
        || -> u64 { std::fs::read_dir(&staging).into_iter().flatten().flatten().map(|e| e.path().metadata().map_or(0, |m| m.len())).sum() };
    while size() < 20_000_000 {
        assert!(child.try_wait().unwrap().is_none(), "finished too soon");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    b.kill();
    assert_eq!(child.wait().unwrap().code(), Some(8));
    let kept = size();
    assert!(names(&b).is_empty(), "a partial file is visible");
    b.open();
    pair(&a, &b);
    let v = a.send(&["big.bin", "laptop"]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < SIZE as u64 - kept + 1_000_000, "{kept} {v}");
    assert!(std::fs::read(b.inbox().join("big.bin")).unwrap() == content);
}

#[test]
fn links_are_never_followed() {
    let (a, b) = two();
    a.write("outside/private.txt", "stays here");
    a.write("dir/a.txt", "1");
    let made =
        std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).args([a.at("dir").join("link"), a.at("outside")]).output().unwrap();
    assert!(made.status.success() && a.at("dir/link/private.txt").exists());
    let v = a.send(&["dir", "laptop"]).ok();
    assert_eq!(v["skipped"][0]["reason"], "link", "{v}");
    assert_eq!(text(&b, "dir/a.txt"), "1");
    assert!(!b.inbox().join("dir/link").exists());
}

/// Settings from before syncing was removed still name a folder for projects.
#[test]
fn older_settings_still_work() {
    let (a, mut b) = two();
    b.kill();
    let settings = b.home().join("settings.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    v["root"] = "D:\\projects".into();
    std::fs::write(&settings, v.to_string()).unwrap();
    b.open();
    pair(&a, &b);
    a.write("a.txt", "1");
    a.send(&["a.txt", "laptop"]).ok();
    assert_eq!(text(&b, "a.txt"), "1");
}

#[test]
fn same_thing_named_twice_is_stored_once() {
    let (a, b) = two();
    a.write("a.txt", "1");
    a.write("copy/a.txt", "1");
    a.write("dir/x", "1");
    let v = a.send(&["a.txt", "a.txt", "copy/a.txt", "dir", "dir", "laptop"]).ok();
    assert_eq!(names(&b), ["a.txt", "dir"], "{v}");
    let already: Vec<bool> = v["saved"].as_array().unwrap().iter().map(|s| s["already_there"].as_bool().unwrap()).collect();
    assert_eq!(already, [false, true, true, false, true]);
}

#[test]
fn stopping_in_the_last_step_keeps_what_arrived() {
    let (a, b) = two();
    let content = noise(5, 3_000_000);
    a.write("dir/large.bin", &content);
    // What is left if the PC loses power while a folder is being put together.
    let left = b.inbox().join(".pcsend/staging/tree/item-0011223344556677");
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(left.join("large.bin"), &content).unwrap();
    let v = a.send(&["dir", "laptop"]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < 5000, "{v}");
    assert!(std::fs::read(b.inbox().join("dir/large.bin")).unwrap() == content);
    assert!(!b.inbox().join(".pcsend").exists(), "nothing is unfinished");
}

/// Removes the test's own registry key.
struct Classes(String);

impl Drop for Classes {
    fn drop(&mut self) {
        let _ = std::process::Command::new("reg").args(["delete", &format!(r"HKCU\{}", self.0), "/f"]).output();
    }
}

#[test]
fn explorer_menu_opens_files_in_the_app() {
    let mut a = Pc::new("desktop");
    a.open();
    let classes = Classes(format!(r"Software\pcsend-test-{}", std::process::id()));
    let run = |args: &[&str]| {
        let out = a.command(a.dir.path(), args).env("PCSEND_CLASSES", &classes.0).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    };
    let read = |kind: &str| {
        let key = format!(r"HKCU\{}\{kind}\shell\pcsend\command", classes.0);
        let out = std::process::Command::new("reg").args(["query", &key, "/ve"]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).split_once("REG_SZ").map(|(_, v)| v.trim().to_string())
    };
    run(&["menu"]);
    let command = read("*").unwrap();
    assert_eq!(read("Directory").as_ref(), Some(&command));
    assert_eq!(command, format!("\"{}\" \"%1\"", env!("CARGO_BIN_EXE_pcsend-open")));

    // Explorer starts it once for each file, all at the same time.
    let mut files: Vec<String> = (0..12).map(|i| a.at(&format!("50% off & more {i}.txt")).display().to_string()).collect();
    let start = |f: &String| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_pcsend-open"));
        c.arg(f).envs(a.command(a.dir.path(), &[]).get_envs().map(|(k, v)| (k.to_owned(), v.unwrap().to_owned()))).spawn().unwrap()
    };
    let all: Vec<_> = files.iter().map(start).collect();
    all.into_iter().for_each(|mut c| assert!(c.wait().unwrap().success()));
    std::thread::sleep(std::time::Duration::from_millis(200));
    let mut chosen = a.chosen.lock().unwrap().clone();
    chosen.sort();
    files.sort();
    assert_eq!(chosen, files);

    run(&["menu", "--remove"]);
    run(&["menu", "--remove"]);
    assert_eq!((read("*"), read("Directory")), (None, None));
}

#[test]
fn only_changed_pieces_of_large_files_are_sent() {
    let (a, b) = two();
    let mut content = noise(7, 20_000_000);
    a.write("video.bin", &content);
    a.write("dir/disk.img", &content);
    a.send(&["video.bin", "dir", "laptop"]).ok();
    let first = content.clone();
    for round in 2..4u8 {
        // Added in the middle, so everything after it moves.
        content.splice(9_000_000..9_000_000, [round; 1000]);
        a.write("video.bin", &content);
        a.write("dir/disk.img", &content);
        for what in ["video.bin", "dir"] {
            let v = a.send(&[what, "laptop"]).ok();
            assert!(v["bytes_sent"].as_u64().unwrap() < 500_000, "{v}");
        }
        assert!(std::fs::read(b.inbox().join(format!("video ({round}).bin"))).unwrap() == content);
        assert!(std::fs::read(b.inbox().join(format!("dir ({round})/disk.img"))).unwrap() == content);
    }
    assert!(std::fs::read(b.inbox().join("video.bin")).unwrap() == first);
}

#[test]
fn interrupted_folder_of_small_files_continues() {
    let (a, mut b) = two();
    for i in 0..3000 {
        a.write(&format!("many/d{}/f{i}.txt", i % 30), format!("file {i}"));
    }
    let mut child = a.command(&a.root(), &["send", "many", "laptop"]).stderr(std::process::Stdio::null()).spawn().unwrap();
    let tree = b.inbox().join(".pcsend/staging/tree");
    let stored = || std::fs::read_dir(&tree).into_iter().flatten().flatten().map(|e| files(&e.path()).len()).sum::<usize>();
    while stored() < 200 {
        assert!(child.try_wait().unwrap().is_none(), "finished too soon");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    b.kill();
    assert_eq!(child.wait().unwrap().code(), Some(8));
    assert!(names(&b).is_empty(), "an unfinished folder is visible");
    b.open();
    pair(&a, &b);
    a.send(&["many", "laptop"]).ok();
    assert_eq!(files(&b.inbox().join("many")), files(&a.at("many")));
    assert_eq!(names(&b), ["many"]);
}

#[test]
fn the_short_command_does_the_same() {
    let (a, b) = two();
    a.write("photo.jpg", "x");
    let short = |args: &[&str]| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_send"));
        c.args(args).current_dir(a.root());
        for (key, value) in a.command(&a.root(), &[]).get_envs() {
            c.env(key, value.unwrap());
        }
        c.output().unwrap()
    };
    let out = short(&["photo.jpg", &b.name, "--json"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(text(&b, "photo.jpg"), "x");
    // Exit codes come through. Without files, it is the same as only pcsend.
    assert_eq!(short(&["photo.jpg", "nobody", "--json"]).status.code(), Some(4));
    assert!(String::from_utf8_lossy(&short(&[]).stderr).contains("Usage: pcsend"));
}

#[test]
fn text_arrives_ready_to_paste() {
    use std::io::Write;
    let (a, b) = two();
    let list = "- uno\n  - dos  ñ 😀\n\n\tcode";
    let v = a.run_in(&a.root(), &["text", list, "laptop"]).ok();
    assert_eq!((v["device"].as_str(), v["bytes"].as_u64()), (Some("laptop"), Some(list.len() as u64)), "{v}");
    // From another command, in the other direction.
    let mut c = b.command(&b.root(), &["text", "-", "desktop", "--json"]).stdin(std::process::Stdio::piped()).spawn().unwrap();
    c.stdin.take().unwrap().write_all(b"\xef\xbb\xbfone\r\ntwo\r\n").unwrap();
    assert!(c.wait().unwrap().success());
    std::thread::sleep(std::time::Duration::from_millis(300));
    let got = |pc: &Pc| pc.texts.lock().unwrap().iter().map(|t| (t["text"].clone(), t["from"].clone())).collect::<Vec<_>>();
    assert_eq!(got(&b), [(Value::from(list), Value::from("desktop"))]);
    assert_eq!(got(&a), [(Value::from("one\ntwo\n"), Value::from("laptop"))]);
    // It is not a file, and it needs a PC and something to say.
    assert!(!b.inbox().exists());
    a.run_in(&a.root(), &["text", "", "laptop"]).code(2);
    a.run_in(&a.root(), &["text", "hi", "tv"]).code(4);
}
