//! Simulates PCs: each has its own settings, name, ports and open pcsend.
#![allow(dead_code)]

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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
        if TcpListener::bind(("127.0.0.1", p)).is_ok() && p != block() {
            return p;
        }
    }
}

pub struct Pc {
    pub name: String,
    pub dir: TempDir,
    pub port: u16,
    pub pair_port: u16,
    /// How long its codes work.
    pub seconds: &'static str,
    open: Option<Child>,
    /// Files that were chosen in Explorer.
    pub chosen: Arc<Mutex<Vec<String>>>,
    /// Texts that arrived, as it prints them.
    pub texts: Arc<Mutex<Vec<Value>>>,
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
        let dir = tempfile::Builder::new().prefix("pcsend-test-").tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("files")).unwrap();
        let pc = Pc {
            name: name.into(),
            dir,
            port: next_port(),
            pair_port: next_port(),
            seconds: "60",
            open: None,
            chosen: Arc::default(),
            texts: Arc::default(),
        };
        std::fs::create_dir_all(pc.home()).unwrap();
        let settings = serde_json::json!({"name": name, "port": pc.port});
        std::fs::write(pc.home().join("settings.json"), settings.to_string()).unwrap();
        pc
    }

    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    pub fn root(&self) -> PathBuf {
        self.dir.path().join("files")
    }

    pub fn at(&self, rel: &str) -> PathBuf {
        self.root().join(rel)
    }

    pub fn write(&self, rel: &str, content: impl AsRef<[u8]>) {
        let path = self.at(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    pub fn command(&self, cwd: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_pcsend"));
        c.args(args)
            .current_dir(cwd)
            .env("PCSEND_HOME", self.home())
            .env("PCSEND_NO_DISCOVERY", "1")
            .env("PCSEND_LOCAL_ONLY", "1")
            .env("PCSEND_PAIR_PORT", self.pair_port.to_string())
            .env("PCSEND_PAIR_SECONDS", self.seconds)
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

    /// Runs `send` from the folder with this PC's files.
    pub fn send(&self, args: &[&str]) -> Ran {
        self.run_in(&self.root(), &[&["send"], args].concat())
    }

    pub fn inbox(&self) -> PathBuf {
        self.home().join("inbox")
    }

    /// Opens pcsend without its window.
    pub fn open(&mut self) {
        let mut child = self.command(self.dir.path(), &["hold"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap()).lines().map_while(Result::ok);
        assert_eq!(out.next().as_deref(), Some(r#"{"ready":true}"#), "{} did not open", self.name);
        let (chosen, texts) = (self.chosen.clone(), self.texts.clone());
        std::thread::spawn(move || {
            for line in out {
                let v: Value = serde_json::from_str(&line).unwrap_or_default();
                if v["text"].is_string() {
                    texts.lock().unwrap().push(v.clone());
                }
                let files = v["files"].as_array().cloned().unwrap_or_default();
                chosen.lock().unwrap().extend(files.iter().filter_map(|f| Some(f.as_str()?.to_string())));
            }
        });
        self.open = Some(child);
    }

    /// Closes it like a person does.
    pub fn close(&mut self) {
        let mut child = self.open.take().unwrap();
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }

    /// Ends it without warning, like a crash.
    pub fn kill(&mut self) {
        if let Some(mut c) = self.open.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        self.kill();
    }
}

/// Runs `pair` and returns the process and its code.
pub fn show_code(pc: &Pc) -> (Child, String) {
    let mut child = pc.command(pc.dir.path(), &["pair", "--json"]).stdout(Stdio::piped()).spawn().unwrap();
    let mut line = String::new();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    // Keeps the pipe open, so the process can print its result.
    std::thread::spawn(move || std::io::copy(&mut out, &mut std::io::sink()));
    let v: Value = serde_json::from_str(&line).unwrap();
    (child, v["code"].as_str().unwrap().to_string())
}

/// Enters a code on one PC that another one shows.
pub fn enter_code(pc: &Pc, on: &Pc, code: &str) -> Ran {
    let address = format!("127.0.0.1:{}", on.pair_port);
    pc.run_in(pc.dir.path(), &["pair", code, "--address", &address])
}

pub fn pair(a: &Pc, b: &Pc) {
    let (mut host, code) = show_code(b);
    enter_code(a, b, &code).ok();
    assert!(host.wait().unwrap().success());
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

/// Every file with its content and time, except pcsend's own.
pub fn files(root: &Path) -> std::collections::BTreeMap<String, (std::time::SystemTime, Vec<u8>)> {
    fn add(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, (std::time::SystemTime, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if e.file_name() == ".pcsend" {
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

/// Two PCs where pcsend is open.
pub fn opened(a: &str, b: &str) -> (Pc, Pc) {
    let (mut a, mut b) = (Pc::new(a), Pc::new(b));
    a.open();
    b.open();
    (a, b)
}

/// Two paired PCs.
pub fn two() -> (Pc, Pc) {
    let (a, b) = opened("desktop", "laptop");
    pair(&a, &b);
    (a, b)
}
