//! Simulates PCs: each has its own settings, name, port and receiver process.
#![allow(dead_code)]

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU16, Ordering};
use tempfile::TempDir;

static PORT: AtomicU16 = AtomicU16::new(1);

/// The first of 100 ports that belong to this test program. Holding the first
/// one open keeps other test programs away from the rest.
fn block() -> u16 {
    static BLOCK: OnceLock<(u16, TcpListener)> = OnceLock::new();
    let reserve = || {
        // Stays below the range Windows uses for outgoing connections.
        let start = std::process::id() % 280;
        let mut blocks = (0..280).map(|i| 20_000 + ((start + i) % 280) as u16 * 100);
        blocks.find_map(|p| Some((p, TcpListener::bind(("127.0.0.1", p)).ok()?))).expect("free ports")
    };
    BLOCK.get_or_init(reserve).0
}

fn next_port() -> u16 {
    loop {
        let p = block() + PORT.fetch_add(1, Ordering::SeqCst) % 100;
        // The receiver listens on every address, so this has to as well.
        if TcpListener::bind(("0.0.0.0", p)).is_ok() && p != block() {
            return p;
        }
    }
}

pub struct Pc {
    pub name: String,
    pub dir: TempDir,
    pub port: u16,
    receiver: Option<Child>,
}

pub struct Ran {
    pub code: i32,
    pub json: Value,
    pub stderr: String,
}

impl Ran {
    #[track_caller]
    pub fn ok(self) -> Value {
        assert_eq!(self.code, 0, "{} {}", self.json, self.stderr);
        self.json
    }

    #[track_caller]
    pub fn code(self, code: i32) -> Value {
        assert_eq!(self.code, code, "{} {}", self.json, self.stderr);
        self.json
    }
}

impl Pc {
    pub fn new(name: &str) -> Pc {
        let dir = tempfile::Builder::new().prefix("agentsend-test-").tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("projects")).unwrap();
        let pc = Pc { name: name.into(), dir, port: next_port(), receiver: None };
        std::fs::create_dir_all(pc.home()).unwrap();
        let settings = serde_json::json!({"name": name, "port": pc.port, "root": pc.root()});
        std::fs::write(pc.home().join("settings.json"), settings.to_string()).unwrap();
        pc
    }

    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    pub fn root(&self) -> PathBuf {
        self.dir.path().join("projects")
    }

    pub fn at(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    pub fn write(&self, rel: &str, content: impl AsRef<[u8]>) {
        let path = self.at(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[track_caller]
    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.at(rel)).unwrap_or_else(|e| panic!("{rel} on {}: {e}", self.name))
    }

    pub fn has(&self, rel: &str) -> bool {
        self.at(rel).exists()
    }

    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_agentsend"));
        c.args(args)
            .current_dir(cwd)
            .env("AGENTSEND_HOME", self.home())
            .env("AGENTSEND_NO_DISCOVERY", "1")
            .env("AGENTSEND_TEST_COMPARE", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null());
        c
    }

    pub fn run_in(&self, cwd: &Path, args: &[&str]) -> Ran {
        let mut all = args.to_vec();
        all.push("--json");
        let out = self.command(cwd, &all).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let last = text.lines().last().unwrap_or("");
        Ran {
            code: out.status.code().unwrap_or(-1),
            json: serde_json::from_str(last).unwrap_or(Value::String(text)),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    /// Runs `sync` from a project folder.
    pub fn sync(&self, project: &str, to: &Pc, extra: &[&str]) -> Ran {
        let mut args = vec!["sync", &to.name];
        args.extend(extra);
        self.run_in(&self.at(project), &args)
    }

    pub fn receive(&mut self) {
        self.receive_with(&[]);
    }

    pub fn receive_with(&mut self, env: &[(&str, &str)]) {
        let mut c = self.command(self.dir.path(), &["receive", "--foreground"]);
        c.envs(env.iter().copied()).stdout(Stdio::null()).stderr(Stdio::null());
        c.stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        // Rewritten on every start, unlike the port, which can still be closing.
        let ready = self.home().join("receive.json");
        for _ in 0..400 {
            let pid = std::fs::read(&ready).ok().and_then(|d| serde_json::from_slice::<Value>(&d).ok()).map(|v| v["pid"].clone());
            if pid == Some(child.id().into()) {
                self.receiver = Some(child);
                return;
            }
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let _ = child.kill();
        let out = child.wait_with_output().unwrap();
        panic!("the receiver of {} did not start: {}", self.name, String::from_utf8_lossy(&out.stderr));
    }

    pub fn kill_receiver(&mut self) {
        if let Some(mut c) = self.receiver.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    #[track_caller]
    pub fn git(&self, project: &str, args: &[&str]) -> String {
        let out = Command::new("git")
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "init.defaultBranch=main"])
            .args(args)
            .current_dir(self.at(project))
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} on {}: {}", self.name, String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    #[track_caller]
    pub fn commit(&self, project: &str, file: &str, content: &str) -> String {
        self.write(&format!("{project}/{file}"), content);
        self.git(project, &["add", file]);
        self.git(project, &["commit", "-q", "-m", &format!("change {file}")]);
        self.git(project, &["rev-parse", "HEAD"])
    }

    /// Everything Git knows, as comparable text.
    #[track_caller]
    pub fn snapshot(&self, project: &str) -> Vec<String> {
        let ask = [
            &["for-each-ref", "--format=%(refname) %(objectname)", "refs/heads", "refs/tags", "refs/stash"][..],
            &["status", "--porcelain", "--branch", "-uall"],
            &["stash", "list", "--format=%H %gs"],
            &["ls-files", "-s"],
        ];
        std::thread::scope(|s| {
            let all: Vec<_> = ask.iter().map(|a| s.spawn(|| self.git(project, a))).collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        })
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        self.kill_receiver();
    }
}

/// Starts `pair` and returns the process and its code.
pub fn show_code(pc: &Pc, pair_port: u16, seconds: &str) -> (Child, String) {
    let mut child = pc
        .command(pc.dir.path(), &["pair", "--json"])
        .env("AGENTSEND_PAIR_PORT", pair_port.to_string())
        .env("AGENTSEND_PAIR_SECONDS", seconds)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    // Keeps the pipe open, so the process can print its result.
    std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
    let v: Value = serde_json::from_str(&line).unwrap();
    (child, v["code"].as_str().unwrap().to_string())
}

pub fn enter_code(pc: &Pc, pair_port: u16, code: &str) -> Ran {
    let address = format!("127.0.0.1:{pair_port}");
    pc.run_in(pc.dir.path(), &["pair", code, "--address", &address])
}

pub fn free_port() -> u16 {
    next_port()
}

/// Repeatable content that does not compress.
pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed + 1;
    std::iter::repeat_with(|| {
        x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        (x >> 33).to_le_bytes()
    })
    .flat_map(|b| [b[0], b[1], b[2]])
    .take(len)
    .collect()
}

/// Every file with its content and time, except Git's and agentsend's own.
pub fn files(root: &Path) -> std::collections::BTreeMap<String, (std::time::SystemTime, Vec<u8>)> {
    fn add(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, (std::time::SystemTime, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if e.file_name() == ".git" || e.file_name() == ".agentsend" {
                continue;
            }
            if p.is_dir() {
                add(root, &p, out);
            } else {
                let name = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                out.insert(name, (p.metadata().unwrap().modified().unwrap(), std::fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = Default::default();
    add(root, root, &mut out);
    out
}

/// Two paired PCs, both receiving.
pub fn two() -> (Pc, Pc) {
    let (mut a, mut b) = (Pc::new("desktop"), Pc::new("laptop"));
    let port = free_port();
    let (mut host, code) = show_code(&b, port, "60");
    enter_code(&a, port, &code).ok();
    assert!(host.wait().unwrap().success());
    a.receive();
    b.receive();
    (a, b)
}

pub fn list(v: &Value) -> Vec<String> {
    v.as_array().unwrap_or_else(|| panic!("not a list: {v}")).iter().map(|x| x.as_str().unwrap().to_string()).collect()
}
