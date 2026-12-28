mod common;
use common::*;
use serde_json::Value;

fn devices(pc: &Pc) -> Vec<Value> {
    pc.run_in(pc.dir.path(), &["devices"]).ok()["devices"].as_array().unwrap().clone()
}

#[test]
fn right_code_pairs_both_ways_until_one_closes() {
    let (a, mut b) = two();
    for (from, to) in [(&a, &b), (&b, &a)] {
        let list = devices(from);
        assert_eq!((list.len(), &list[0]["name"], &list[0]["online"]), (1, &to.name.as_str().into(), &true.into()));
    }
    b.close();
    // It said goodbye, so it is not even listed as offline.
    assert!(devices(&a).is_empty());
    // Opening it again does not bring the pairing back.
    b.open();
    a.write("a.txt", "x");
    assert_eq!(a.send(&["a.txt", "laptop"]).code(4)["error"], "not_paired");
    for file in ["peers.json", "cert.der", "key.dpapi"] {
        assert!(!b.home().join(file).exists(), "{file}");
    }
}

#[test]
fn three_wrong_codes_cancel_pairing() {
    let (a, b) = opened("a", "b");
    let (mut host, code) = show_code(&b);
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..3 {
        assert_eq!(enter_code(&a, &b, wrong).code(10)["error"], "pairing");
    }
    assert_eq!(host.wait().unwrap().code(), Some(10));
    assert_ne!(enter_code(&a, &b, &code).code, 0);
    assert!(devices(&a).is_empty());
}

#[test]
fn code_expires_and_works_once() {
    let mut late = Pc::new("late");
    late.seconds = "1";
    late.open();
    assert_eq!(show_code(&late).0.wait().unwrap().code(), Some(10));

    let (a, b) = opened("a", "b");
    let (mut host, code) = show_code(&b);
    enter_code(&a, &b, &code).ok();
    assert!(host.wait().unwrap().success());
    assert_eq!(enter_code(&late, &b, &code).code(3)["error"], "device_offline");
}

#[test]
fn removed_pc_cannot_send_anything() {
    let (a, b) = two();
    a.write("a.txt", "hello");
    b.run_in(b.dir.path(), &["pair", "--remove", "desktop"]).ok();
    assert_eq!(a.send(&["a.txt", "laptop"]).code(4)["error"], "not_paired");
    assert!(!b.inbox().exists());
    b.write("b.txt", "hello");
    assert_eq!(b.send(&["b.txt", "desktop"]).code(4)["error"], "not_paired");
    assert!(!a.inbox().exists());
}

#[test]
fn pairing_again_after_a_crash_replaces_the_old_entry() {
    let (a, mut b) = two();
    b.kill();
    assert_eq!(devices(&a)[0]["online"], false);
    b.open();
    pair(&a, &b);
    let list = devices(&a);
    assert_eq!((list.len(), &list[0]["name"], &list[0]["online"]), (1, &"laptop".into(), &true.into()));
}

#[test]
fn commands_can_run_at_the_same_time() {
    let (a, b) = two();
    std::thread::scope(|s| {
        for i in 0..6 {
            let a = &a;
            s.spawn(move || {
                let name = format!("{i}.txt");
                a.write(&name, &name);
                a.send(&[&name, "laptop"]).ok();
                assert_eq!(devices(a).len(), 1);
            });
        }
    });
    (0..6).for_each(|i| assert_eq!(std::fs::read_to_string(b.inbox().join(format!("{i}.txt"))).unwrap(), format!("{i}.txt")));
}

#[test]
fn unknown_and_offline_devices_have_clear_errors() {
    let (mut a, mut b) = two();
    a.write("a.txt", "x");
    assert_eq!(a.send(&["a.txt", "nobody"]).code(4)["error"], "not_paired");
    b.kill();
    let v = a.send(&["a.txt", "laptop"]).code(3);
    assert_eq!((v["error"].as_str(), v["retryable"].as_bool()), (Some("device_offline"), Some(true)));
    assert_eq!(a.send(&[]).code(2)["error"], "usage");
    // Only addresses on the local network or Tailscale are ever tried.
    assert_eq!(a.send(&["a.txt", "laptop", "--address", "8.8.8.8"]).code(9)["error"], "rejected");
    // Without the app nothing works, and nothing hangs.
    a.close();
    for args in [&["send", "a.txt", "laptop"][..], &["devices"], &["pair"], &["pair", "123456"]] {
        let v = a.run_in(&a.root(), args).code(4);
        assert!(v["message"].as_str().unwrap().contains("not open"), "{v}");
    }
}
