//! Lets commands use the open app, which has the keys. Only the same Windows user on this PC can.
//!
//! It is a named pipe with a random name, written to pcsend's own folder. One side talks at a time.

use crate::config::{Config, Peer, random_hex, write_atomic};
use crate::error::{Context, Error, Kind, Result, err};
use crate::send::Outcome;
use crate::text::{self, Text};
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
    /// With true, also looks which ones are online.
    Devices(bool),
    Remove(String),
    /// Chooses files in the app, and shows it.
    Open(Vec<PathBuf>),
    /// Shows a code until another PC enters it.
    Host,
    Join {
        code: String,
        address: Option<String>,
        with: Option<String>,
    },
    Text {
        text: Text,
        to: String,
        address: Option<String>,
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
    Opened,
    Failed(Error),
    /// The PC that got the text, and how it was reached.
    TextSent(String, String),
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

/// What happens with files that were chosen in Explorer.
pub type OnFiles = dyn Fn(Vec<PathBuf>) -> Result<()> + Send + Sync;

/// Answers commands until pcsend closes. Only one can be open.
pub struct Door {
    _lock: File,
    working: Arc<AtomicUsize>,
}

impl Door {
    pub fn open(config: &Config, on_files: Arc<OnFiles>) -> Result<Door> {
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
                let (config, count, on_files) = (config.clone(), count.clone(), on_files.clone());
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let work = std::panic::AssertUnwindSafe(|| {
                        let answer =
                            read(&mut pipe).and_then(|call| act(&config, call, &mut pipe, &*on_files)).unwrap_or_else(Answer::Failed);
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
fn act(config: &Config, call: Call, pipe: &mut File, on_files: &OnFiles) -> Result<Answer> {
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
        Call::Devices(true) => Answer::Devices(net::devices(config)?),
        Call::Devices(false) => Answer::Devices(config.peers().into_iter().map(|p| (p, None)).collect()),
        Call::Open(files) => {
            on_files(files)?;
            Answer::Opened
        }
        Call::Remove(name) => {
            let peer = config.find_peer(&name)?;
            pair::part(config, &peer);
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
        Call::Text { text, to, address } => {
            let (device, via) = text::send(config, &text, &to, address.as_deref())?;
            Answer::TextSent(device, via)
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

/// Hands files to the app, and opens it first if necessary.
/// Explorer starts one command for each selected file, all at the same time.
pub fn open_with(config: &Config, files: Vec<PathBuf>) -> Result<()> {
    let one_opens = File::options().create(true).truncate(false).write(true).open(config.home.join("open.first"));
    let one_opens = one_opens.context("cannot use pcsend's folder")?;
    one_opens.lock().context("cannot use pcsend's folder")?;
    let pipe = match knock(config)? {
        Some(p) => p,
        None => {
            crate::service::open_window()?;
            let end = Instant::now() + Duration::from_secs(15);
            loop {
                std::thread::sleep(Duration::from_millis(50));
                match knock(config)? {
                    Some(p) => break p,
                    None if Instant::now() < end => {}
                    None => return err(Kind::Setup, "the pcsend window did not open"),
                }
            }
        }
    };
    drop(one_opens);
    ask(pipe, &Call::Open(files), |_| {}).map(drop)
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

    #[test]
    fn only_one_can_be_open() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().into());
        assert!(knock(&config).unwrap().is_none());
        let first = Door::open(&config, Arc::new(|_| Ok(()))).unwrap();
        assert!(Door::open(&config, Arc::new(|_| Ok(()))).is_err_and(|e| e.kind == Kind::Busy));
        assert!(knock(&config).unwrap().is_some());
        drop(first);
        assert!(knock(&config).unwrap().is_none());
    }
}
