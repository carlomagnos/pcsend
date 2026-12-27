mod common;
use common::*;
use serde_json::Value;

fn send(from: &Pc, args: &[&str]) -> Ran {
    from.run_in(&from.root(), &[&["send"], args].concat())
}

fn inbox(pc: &Pc) -> std::path::PathBuf {
    pc.home().join("inbox")
}

fn names(pc: &Pc) -> Vec<String> {
    let mut all: Vec<String> = std::fs::read_dir(inbox(pc)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    all.retain(|n| n != ".agentsend");
    all.sort();
    all
}

fn text(pc: &Pc, rel: &str) -> String {
    std::fs::read_to_string(inbox(pc).join(rel)).unwrap_or_else(|e| panic!("{rel}: {e}"))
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
    let v = send(&a, &["photo.jpg", "code", "laptop"]).ok();
    assert_eq!(v["files"], 5, "{v}");
    assert_eq!(names(&b), ["code", "photo.jpg"]);
    assert_eq!(files(&inbox(&b).join("code")), files(&a.at("code")));
    assert!(inbox(&b).join("code/empty/inner").is_dir());
    assert_eq!(v["saved"][0]["path"], inbox(&b).join("photo.jpg").display().to_string());
    // Sending works in both directions, and the synced projects stay out of it.
    b.write("reply.txt", "thanks");
    send(&b, &["reply.txt", "desktop"]).ok();
    assert_eq!(text(&a, "reply.txt"), "thanks");
    assert!(!b.has("code") && !b.has("photo.jpg"));
}

#[test]
fn nothing_in_the_inbox_is_replaced() {
    let (a, b) = two();
    a.write("note.txt", "one");
    a.write("dir/a.txt", "one");
    a.write("dir/large.bin", noise(1, 2_000_000));
    send(&a, &["note.txt", "dir", "laptop"]).ok();
    // The same again is not stored twice.
    let v = send(&a, &["note.txt", "dir", "laptop"]).ok();
    assert!(v["saved"].as_array().unwrap().iter().all(|s| s["already_there"] == true), "{v}");
    assert!(v["bytes_sent"].as_u64().unwrap() < 2000);
    assert_eq!(names(&b), ["dir", "note.txt"]);
    // A new version gets a new name, and only what is new is sent.
    a.write("note.txt", "two");
    a.write("dir/a.txt", "two");
    let v = send(&a, &["note.txt", "dir", "laptop"]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < 5000, "{v}");
    assert_eq!(names(&b), ["dir", "dir (2)", "note (2).txt", "note.txt"]);
    assert_eq!((text(&b, "note.txt"), text(&b, "note (2).txt")), ("one".into(), "two".into()));
    assert_eq!((text(&b, "dir/a.txt"), text(&b, "dir (2)/a.txt")), ("one".into(), "two".into()));
    assert_eq!(std::fs::read(inbox(&b).join("dir (2)/large.bin")).unwrap(), noise(1, 2_000_000));
    // Two files with the same name from different folders.
    a.write("x/same.txt", "x");
    a.write("y/same.txt", "y");
    send(&a, &["x/same.txt", "y/same.txt", "laptop"]).ok();
    assert_eq!((text(&b, "same.txt"), text(&b, "same (2).txt")), ("x".into(), "y".into()));
}

#[test]
fn risky_things_stay_behind() {
    let (a, b) = two();
    a.write("app/.env", "KEY=1");
    a.write("app/main.rs", "1");
    std::fs::create_dir_all(a.at("app/.git/hooks")).unwrap();
    a.write("app/.git/hooks/post-checkout", "danger");
    let v = send(&a, &["app", "laptop"]).ok();
    assert_eq!(v["skipped"].as_array().unwrap().len(), 2, "{v}");
    assert!(!inbox(&b).join("app/.git").exists() && !inbox(&b).join("app/.env").exists());
    send(&a, &["app", "laptop", "--include-secrets"]).ok();
    assert_eq!(text(&b, "app (2)/.env"), "KEY=1");
    // Naming a file is clear enough.
    send(&a, &["app/.env", "laptop"]).ok();
    assert_eq!(text(&b, ".env"), "KEY=1");
}

#[test]
fn problems_have_clear_answers() {
    let (a, mut b) = two();
    a.write("a.txt", "1");
    assert_eq!(send(&a, &["missing.txt", "laptop"]).code(5)["error"], "source");
    assert_eq!(send(&a, &["a.txt", "nobody"]).code(4)["error"], "not_paired");
    send(&a, &["a.txt"]).code(2);
    let devices = |pc: &Pc| -> Value { pc.run_in(&pc.root(), &["devices"]).ok()["devices"][0].clone() };
    assert_eq!((&devices(&a)["name"], &devices(&a)["online"]), (&"laptop".into(), &true.into()));
    b.kill_receiver();
    assert_eq!(devices(&a)["online"], false);
    send(&a, &["a.txt", "laptop"]).code(3);
}

#[test]
fn interrupted_send_continues() {
    let (a, mut b) = two();
    const SIZE: usize = 250_000_000;
    let content = noise(2, SIZE);
    a.write("big.bin", &content);
    let mut child = a.command(&a.root(), &["send", "big.bin", "laptop"]).stderr(std::process::Stdio::null()).spawn().unwrap();
    let staging = inbox(&b).join(".agentsend/staging");
    let size =
        || -> u64 { std::fs::read_dir(&staging).into_iter().flatten().flatten().map(|e| e.path().metadata().map_or(0, |m| m.len())).sum() };
    while size() < 20_000_000 {
        assert!(child.try_wait().unwrap().is_none(), "finished too soon");
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    b.kill_receiver();
    assert_eq!(child.wait().unwrap().code(), Some(8));
    let kept = size();
    assert!(names(&b).is_empty(), "a partial file is visible");
    b.receive();
    let v = send(&a, &["big.bin", "laptop"]).ok();
    assert!(v["bytes_sent"].as_u64().unwrap() < SIZE as u64 - kept + 1_000_000, "{kept} {v}");
    assert!(std::fs::read(inbox(&b).join("big.bin")).unwrap() == content);
}

#[test]
fn receiving_files_needs_no_project_folder() {
    let (a, mut b) = two();
    b.kill_receiver();
    let settings = b.home().join("settings.json");
    let mut v: Value = serde_json::from_slice(&std::fs::read(&settings).unwrap()).unwrap();
    v.as_object_mut().unwrap().remove("root");
    std::fs::write(&settings, v.to_string()).unwrap();
    b.receive();
    a.write("a.txt", "1");
    send(&a, &["a.txt", "laptop"]).ok();
    assert_eq!(text(&b, "a.txt"), "1");
    a.write("app/a.txt", "1");
    assert_eq!(a.sync("app", &b, &[]).code(11)["error"], "setup");
}
