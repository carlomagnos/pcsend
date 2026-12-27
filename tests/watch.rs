mod common;
use common::*;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

struct Watch(Child, Receiver<Value>);

impl Watch {
    fn start(from: &Pc, to: &Pc) -> Watch {
        let args = ["sync", &to.name, "--watch", "--json"];
        let mut child = from.command(&from.at("app"), &args).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            out.lines().map_while(Result::ok).for_each(|l| drop(tx.send(serde_json::from_str(&l).unwrap())));
        });
        Watch(child, rx)
    }

    #[track_caller]
    fn next(&self) -> Value {
        self.1.recv_timeout(Duration::from_secs(30)).expect("a result")
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[track_caller]
fn until(what: &str, check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(start.elapsed() < Duration::from_secs(30), "{what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn same(pc: &Pc, file: &str, content: &str) -> bool {
    std::fs::read_to_string(pc.at(file)).is_ok_and(|t| t == content)
}

#[test]
fn saves_arrive_by_themselves() {
    let (a, mut b) = two();
    a.write("app/.gitignore", "build/\n");
    a.write("app/a.txt", "1");
    let watch = Watch::start(&a, &b);
    assert_eq!(watch.next()["counts"]["added"], 2);
    a.write("app/a.txt", "second");
    until("the edit arrives", || same(&b, "app/a.txt", "second"));
    assert_eq!(list(&watch.next()["changed"]), ["a.txt"]);
    // Ignored files cause nothing, and the next change is still noticed.
    a.write("app/build/out.bin", "x");
    assert!(watch.1.recv_timeout(Duration::from_secs(2)).is_err());
    a.write("app/new/b.txt", "1");
    until("the new file arrives", || same(&b, "app/new/b.txt", "1"));
    assert_eq!(list(&watch.next()["added"]), ["new/b.txt"]);

    // It reports a lost PC once, and catches up later.
    b.kill_receiver();
    a.write("app/a.txt", "while away");
    assert_eq!(watch.next()["error"], "device_offline");
    b.receive();
    until("it catches up", || same(&b, "app/a.txt", "while away"));
    assert_eq!(list(&watch.next()["changed"]), ["a.txt"]);
}

#[test]
fn two_pcs_can_watch_each_other() {
    let (a, b) = two();
    std::fs::create_dir_all(a.at("app")).unwrap();
    a.git("app", &["init", "-q", "-b", "main"]);
    a.commit("app", "a.txt", "1");
    a.write("app/loose.txt", "1");
    let there = Watch::start(&a, &b);
    there.next();
    let back = Watch::start(&b, &a);
    back.next();
    b.write("app/a.txt", "from the laptop");
    until("their edit arrives here", || same(&a, "app/a.txt", "from the laptop"));
    a.write("app/loose.txt", "from the desktop");
    until("our edit arrives there", || same(&b, "app/loose.txt", "from the desktop"));
    a.git("app", &["commit", "-q", "-a", "-m", "both"]);
    let head = a.git("app", &["rev-parse", "HEAD"]);
    until("our commit arrives there", || b.git("app", &["rev-parse", "HEAD"]) == head);
    // A deleted file must not come back from the other PC.
    std::fs::remove_file(a.at("app/loose.txt")).unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert!(!a.has("app/loose.txt"));
    // They come to rest instead of answering each other forever.
    let start = Instant::now();
    loop {
        std::thread::sleep(Duration::from_secs(3));
        let more: Vec<Value> = there.1.try_iter().chain(back.1.try_iter()).collect();
        if more.is_empty() {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(40), "{more:#?}");
    }
}
