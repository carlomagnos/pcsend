mod common;
use common::*;

#[test]
fn right_code_pairs_both_ways() {
    let (a, b) = two();
    for (from, to) in [(&a, &b), (&b, &a)] {
        let v = from.run_in(from.dir.path(), &["pair", "--list"]).ok();
        assert_eq!(v["devices"][0]["name"], to.name.as_str());
        assert_eq!(v["devices"][0]["online"], true);
    }
}

#[test]
fn three_wrong_codes_cancel_pairing() {
    let (a, b) = (Pc::new("a"), Pc::new("b"));
    let port = free_port();
    let (mut host, code) = show_code(&b, port, "60");
    let wrong = if code == "000000" { "000001" } else { "000000" };
    for _ in 0..3 {
        assert_eq!(enter_code(&a, port, wrong).code(10)["error"], "pairing");
    }
    assert_eq!(host.wait().unwrap().code(), Some(10));
    assert_ne!(enter_code(&a, port, &code).code, 0);
    assert_eq!(a.run_in(a.dir.path(), &["pair", "--list"]).ok()["devices"].as_array().unwrap().len(), 0);
}

#[test]
fn code_expires_and_works_once() {
    let (a, b) = (Pc::new("a"), Pc::new("b"));
    let port = free_port();
    let (mut host, _) = show_code(&b, port, "1");
    assert_eq!(host.wait().unwrap().code(), Some(10));

    let (mut host, code) = show_code(&b, port, "60");
    enter_code(&a, port, &code).ok();
    assert!(host.wait().unwrap().success());
    let c = Pc::new("c");
    assert_eq!(enter_code(&c, port, &code).code(3)["error"], "device_offline");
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
fn unknown_and_offline_devices_have_clear_errors() {
    let (a, mut b) = two();
    a.write("a.txt", "x");
    assert_eq!(a.send(&["a.txt", "nobody"]).code(4)["error"], "not_paired");
    b.kill_receiver();
    let v = a.send(&["a.txt", "laptop"]).code(3);
    assert_eq!((v["error"].as_str(), v["retryable"].as_bool()), (Some("device_offline"), Some(true)));
    assert_eq!(a.send(&[]).code(2)["error"], "usage");
    // Only addresses on the local network or Tailscale are ever tried.
    assert_eq!(a.send(&["a.txt", "laptop", "--address", "8.8.8.8"]).code(9)["error"], "rejected");
}
