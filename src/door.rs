//! Lets commands use the open app, which has the keys. Only the same Windows user on this PC can.
//!
//! It is a named pipe with a random name, written to pcsend's own folder. One side talks at a time.

use crate::config::{Config, Peer, random_hex, write_atomic};
use crate::error::{Context, Error, Kind, Result, err};
use crate::send::Outcome;
use crate::{net, pair, send};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW};
use windows_sys::Win32::Security::{GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::Storage::FileSystem::{PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, PIPE_REJECT_REMOTE_CLIENTS, PIPE_UNLIMITED_INSTANCES};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const NOT_FOUND: i32 = ERROR_FILE_NOT_FOUND as i32;
const BUSY: i32 = ERROR_PIPE_BUSY as i32;
const LONGEST: usize = 16 << 20;

#[derive(Serialize, Deserialize)]
pub enum Call {
    Send {
        files: Vec<PathBuf>,
        to: String,
        address: Option<String>,
        secrets: bool,
    },
    Devices,
    Remove(String),
    /// Shows a code until another PC enters it.
    Host,
    Join {
        code: String,
        address: Option<String>,
        with: Option<String>,
    },
}

#[derive(Serialize, Deserialize)]
pub enum Answer {
    Progress(u64, u64),
    Code(String),
    Left(Duration),
    // The rest end the call.
    Sent(Outcome),
    /// Each PC, and how it is reached if it is online.
    Devices(Vec<(Peer, Option<String>)>),
    Peer(Peer),
    Failed(Error),
}

fn write(pipe: &mut File, m: &impl Serialize) -> Result<()> {
    let data = postcard::to_stdvec(m).map_err(|e| Error::new(Kind::Usage, e.to_string()))?;
    let all = [&(data.len() as u32).to_le_bytes()[..], &data].concat();
    pipe.write_all(&all).map_err(|_| Error::new(Kind::Interrupted, "the other side stopped"))
}

fn read<T: DeserializeOwned>(pipe: &mut File) -> Result<T> {
    let closed = |_| Error::new(Kind::Interrupted, "pcsend was closed");
    let mut size = [0; 4];
    pipe.read_exact(&mut size).map_err(closed)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > LONGEST {
        return err(Kind::Internal, "message too large");
    }
    let mut data = vec![0; size];
    pipe.read_exact(&mut data).map_err(closed)?;
    postcard::from_bytes(&data).map_err(|_| Error::new(Kind::Rejected, "the open pcsend is another version. Close it and open it again"))
}

fn windows(what: &str) -> Error {
    Error::new(Kind::Setup, format!("{what}: {}", std::io::Error::last_os_error()))
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Access rules that allow only the current user.
fn only_me() -> Result<Vec<u16>> {
    let mut token = null_mut();
    // Aligned for the structure at its start. The longest possible answer has 84 bytes.
    let (mut user, mut size) = ([0u64; 32], 0);
    let mut text = null_mut();
    // SAFETY: the buffer is large enough and outlives its use, and Windows allocates `text`, which is copied and freed.
    unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(windows("cannot read the current user"));
        }
        let ok = GetTokenInformation(token, TokenUser, user.as_mut_ptr().cast(), size_of_val(&user) as u32, &mut size);
        CloseHandle(token);
        if ok == 0 || ConvertSidToStringSidW((*user.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut text) == 0 {
            return Err(windows("cannot read the current user"));
        }
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(wide(&format!("D:P(A;;GA;;;{sid})")))
    }
}

fn create(name: &str, rules: &[u16]) -> Result<File> {
    let name = wide(&format!(r"\\.\pipe\{name}"));
    let mut descriptor = null_mut();
    // SAFETY: the strings end with a zero and outlive the calls. The new handle has one owner.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(rules.as_ptr(), 1, &mut descriptor, null_mut()) == 0 {
            return Err(windows("cannot protect the pipe"));
        }
        let security =
            SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor, bInheritHandle: 0 };
        let pipe = CreateNamedPipeW(
            name.as_ptr(),
            PIPE_ACCESS_DUPLEX,
            PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            1 << 16,
            1 << 16,
            0,
            &security,
        );
        let result =
            if pipe == INVALID_HANDLE_VALUE { Err(windows("cannot open a pipe for commands")) } else { Ok(File::from_raw_handle(pipe)) };
        LocalFree(descriptor);
        result
    }
}

/// Answers commands until pcsend closes. Only one can be open.
pub struct Door {
    _lock: File,
    working: Arc<AtomicUsize>,
}

impl Door {
    pub fn open(config: &Config) -> Result<Door> {
        let lock = open_lock(config)?;
        // A command that looks if pcsend is open holds the lock for a moment.
        let end = Instant::now() + Duration::from_millis(300);
        let locked = loop {
            match lock.try_lock() {
                Err(std::fs::TryLockError::WouldBlock) if Instant::now() < end => std::thread::sleep(Duration::from_millis(10)),
                result => break result,
            }
        };
        match locked {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return err(Kind::Busy, "pcsend is already open in another window"),
            Err(std::fs::TryLockError::Error(e)) => return Err(e).context("cannot lock pcsend's folder"),
        }
        let (name, rules) = (format!("pcsend-{}", random_hex(16)), only_me()?);
        let mut next = create(&name, &rules)?;
        write_atomic(&config.home.join("open"), name.as_bytes())?;
        let working = Arc::new(AtomicUsize::new(0));
        let (config, count) = (config.clone(), working.clone());
        std::thread::spawn(move || {
            loop {
                // SAFETY: the handle is open, and without the last argument the call simply waits.
                let ok = unsafe { ConnectNamedPipe(next.as_raw_handle(), null_mut()) } != 0;
                let ok = ok || std::io::Error::last_os_error().raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32);
                let fresh = loop {
                    match create(&name, &rules) {
                        Ok(p) => break p,
                        Err(_) => std::thread::sleep(Duration::from_millis(100)),
                    }
                };
                let mut pipe = std::mem::replace(&mut next, fresh);
                if !ok {
                    continue;
                }
                let (config, count) = (config.clone(), count.clone());
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let work = std::panic::AssertUnwindSafe(|| {
                        let answer = read(&mut pipe).and_then(|call| act(&config, call, &mut pipe)).unwrap_or_else(Answer::Failed);
                        // Waits until it was read, because closing could drop it.
                        let _ = write(&mut pipe, &answer).map(|_| pipe.sync_all());
                    });
                    let _ = std::panic::catch_unwind(work);
                    count.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Ok(Door { _lock: lock, working })
    }

    /// True while a command is using it.
    pub fn working(&self) -> bool {
        self.working.load(Ordering::SeqCst) > 0
    }
}

fn open_lock(config: &Config) -> Result<File> {
    File::options().create(true).truncate(false).write(true).open(config.home.join("open.lock")).context("cannot use pcsend's folder")
}

/// Does what a command asked. If the command was stopped, writing fails and that stops the work.
fn act(config: &Config, call: Call, pipe: &mut File) -> Result<Answer> {
    Ok(match call {
        Call::Send { files, to, address, secrets } => {
            let mut last: Option<Instant> = None;
            Answer::Sent(send::send(config, &files, &to, address.as_deref(), secrets, &mut |done, total| {
                if last.is_none_or(|l| l.elapsed() > Duration::from_millis(40)) || done == total {
                    last = Some(Instant::now());
                    write(pipe, &Answer::Progress(done, total))?;
                }
                Ok(())
            })?)
        }
        Call::Devices => Answer::Devices(net::devices(config)?),
        Call::Remove(name) => {
            let peer = config.find_peer(&name)?;
            pair::part(config, &peer)?;
            Answer::Peer(peer)
        }
        Call::Host => {
            let code = Arc::new(pair::Code::new());
            let mut shown = false;
            let peer = pair::host(config, &code, |left| {
                // The first call comes when it is ready.
                let first = std::mem::replace(&mut shown, true) || write(pipe, &Answer::Code(code.digits.clone())).is_ok();
                first && write(pipe, &Answer::Left(left)).is_ok()
            })?;
            Answer::Peer(peer)
        }
        Call::Join { code, address, with } => Answer::Peer(pair::join(config, &code, address.as_deref(), with.as_deref())?),
    })
}

/// The open pcsend, if there is one.
pub fn knock(config: &Config) -> Result<Option<File>> {
    let end = Instant::now() + Duration::from_secs(3);
    loop {
        // Shared, so commands that look at the same time do not take each other for the app.
        if open_lock(config)?.try_lock_shared().is_ok() {
            return Ok(None);
        }
        let name = std::fs::read_to_string(config.home.join("open")).unwrap_or_default();
        let mut how = File::options();
        // It may see who asks, but not act in their name.
        how.read(true).write(true).security_qos_flags(SECURITY_IDENTIFICATION);
        match how.open(format!(r"\\.\pipe\{name}")) {
            Ok(pipe) => return Ok(Some(pipe)),
            // It is just opening, or taking another command.
            Err(e) if Instant::now() < end && matches!(e.raw_os_error(), Some(NOT_FOUND | BUSY)) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(Error::new(Kind::Busy, format!("the open pcsend does not answer: {e}"))),
        }
    }
}

/// Asks the open pcsend, and passes on what it says before the final answer.
pub fn ask(mut pipe: File, call: &Call, mut meanwhile: impl FnMut(Answer)) -> Result<Answer> {
    write(&mut pipe, call)?;
    loop {
        match read(&mut pipe)? {
            Answer::Failed(e) => return Err(e),
            a @ (Answer::Progress(..) | Answer::Code(_) | Answer::Left(_)) => meanwhile(a),
            a => return Ok(a),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::Receiver;

    struct Pc {
        dir: tempfile::TempDir,
        config: Config,
        _receiver: Receiver,
        door: Door,
    }

    fn pc(name: &str) -> Pc {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().join("home")).temporary().unwrap();
        std::fs::create_dir_all(&config.home).unwrap();
        // The port is taken, so another one is chosen.
        let settings = crate::config::Settings { name: Some(name.into()), inbox: Some(dir.path().join("inbox")), port: Some(1) };
        config.save_settings(&settings).unwrap();
        let _receiver = Receiver::start(&config).unwrap();
        let door = Door::open(&config).unwrap();
        Pc { dir, config, _receiver, door }
    }

    fn ask_it(pc: &Pc, call: Call) -> Result<Answer> {
        // A command only knows the folder.
        ask(knock(&Config::at(pc.config.home.clone())).unwrap().unwrap(), &call, |_| {})
    }

    fn peers(pc: &Pc) -> Vec<String> {
        pc.config.peers().unwrap().into_iter().map(|p| p.name).collect()
    }

    fn pair_them(a: &Pc, b: &Pc) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            s.spawn(move || {
                let pipe = knock(&b.config).unwrap().unwrap();
                let code = |x| {
                    if let Answer::Code(c) = x {
                        tx.send(c).unwrap()
                    }
                };
                assert!(matches!(ask(pipe, &Call::Host, code), Ok(Answer::Peer(_))));
            });
            let code = rx.recv().unwrap();
            let join = Call::Join { code, address: Some("127.0.0.1".into()), with: None };
            assert!(matches!(ask_it(a, join), Ok(Answer::Peer(p)) if p.name == "b"));
        });
    }

    /// Without a name or password, Windows treats a program like another user.
    #[test]
    fn other_users_cannot_open_the_pipe() {
        use windows_sys::Win32::Security::{ImpersonateAnonymousToken, RevertToSelf};
        use windows_sys::Win32::System::Threading::GetCurrentThread;
        let as_nobody = |rules: &[u16]| {
            let name = format!("pcsend-test-{}", random_hex(16));
            let _pipe = create(&name, rules).unwrap();
            // SAFETY: only this thread changes its user, and it changes back at once.
            unsafe {
                assert_ne!(ImpersonateAnonymousToken(GetCurrentThread()), 0);
                let opened = File::open(format!(r"\\.\pipe\{name}"));
                assert_ne!(RevertToSelf(), 0);
                opened.map(drop).map_err(|e| e.raw_os_error())
            }
        };
        // Shows that the check itself works: here everybody is allowed.
        assert_eq!(as_nobody(&wide("D:(A;;GA;;;WD)(A;;GA;;;AN)")), Ok(()));
        assert_eq!(as_nobody(&only_me().unwrap()), Err(Some(5)));
    }

    /// One test, because pairing has a fixed port.
    #[test]
    fn commands_use_the_open_app_and_nothing_is_kept() {
        let (a, b) = (pc("a"), pc("b"));
        assert!(Door::open(&a.config).is_err_and(|e| e.kind == Kind::Busy));
        pair_them(&a, &b);
        let file = a.dir.path().join("x.txt");
        std::fs::write(&file, "hello").unwrap();
        let send = |to: &str| Call::Send { files: vec![file.clone()], to: to.into(), address: None, secrets: false };
        // Two at once.
        std::thread::scope(|s| {
            let both = [s.spawn(|| ask_it(&a, send("b"))), s.spawn(|| ask_it(&a, send("b")))];
            both.into_iter().for_each(|r| assert!(matches!(r.join().unwrap(), Ok(Answer::Sent(_)))));
        });
        assert_eq!(std::fs::read_to_string(b.dir.path().join("inbox/x.txt")).unwrap(), "hello");
        assert!(ask_it(&a, send("nobody")).is_err_and(|e| e.kind == Kind::NotPaired));
        assert!(matches!(ask_it(&b, Call::Devices), Ok(Answer::Devices(d)) if d[0].0.name == "a" && d[0].1.is_some()));
        for pc in [&a, &b] {
            for secret in ["peers.json", "cert.der", "key.dpapi"] {
                assert!(!pc.config.home.join(secret).exists(), "{secret}");
            }
        }
        // Pairing again, after a crash, replaces the old entry.
        pair_them(&a, &b);
        assert_eq!((peers(&a), peers(&b)), (vec!["b".to_string()], vec!["a".to_string()]));
        // The other PC forgets one that closes.
        pair::leave(&a.config);
        let end = Instant::now() + Duration::from_secs(5);
        while !peers(&b).is_empty() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(peers(&b).is_empty() && peers(&a).is_empty());
        while a.door.working() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!a.door.working());
    }
}
