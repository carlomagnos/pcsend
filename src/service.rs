//! The background receiver, its firewall rule and start at login.

use crate::config::{Config, Identity, write_atomic};
use crate::error::{Context, Error, Kind, Result, err};
use crate::net::{self, Conn, RECEIVE_SERVICE};
use crate::tls::{self, Trust};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::net::TcpListener;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

const NO_WINDOW: u32 = 0x0800_0000;
const NEW_GROUP: u32 = 0x0000_0200;
const BREAKAWAY: u32 = 0x0100_0000;
const TASK: &str = "pcsend";
const MAX_CONNECTIONS: usize = 16;

/// A command that never opens a console window.
pub fn quiet(program: &str) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(NO_WINDOW).stdin(Stdio::null());
    c
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Running {
    pub pid: u32,
    pub port: u16,
    pub exe: String,
}

fn open_lock(config: &Config) -> Result<File> {
    File::options().create(true).truncate(false).write(true).open(config.home.join("receive.lock")).context("cannot open the receiver lock")
}

pub fn running(config: &Config) -> Result<Option<Running>> {
    if open_lock(config)?.try_lock().is_ok() {
        return Ok(None);
    }
    Ok(std::fs::read(config.home.join("receive.json")).ok().and_then(|d| serde_json::from_slice(&d).ok()))
}

pub fn log(config: &Config, line: &str) {
    use std::io::Write;
    let path = config.home.join("receive.log");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 1 << 20) {
        let _ = std::fs::rename(&path, config.home.join("receive.old.log"));
    }
    if let Ok(mut f) = File::options().create(true).append(true).open(path) {
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let _ = writeln!(f, "{secs} {line}");
    }
}

/// Receives until stopped. Used by the background process and by `--foreground`.
pub fn serve(config: &Config) -> Result<()> {
    let lock = open_lock(config)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::Error(e)) => return Err(e).context("cannot lock the receiver"),
        Err(std::fs::TryLockError::WouldBlock) => return err(Kind::Busy, "pcsend is already receiving"),
    }
    let id = config.identity()?;
    let port = config.port()?;
    let stop = config.home.join("receive.stop");
    let _ = std::fs::remove_file(&stop);
    let listener = net::listen(port)?;
    let _announcement = net::announce(RECEIVE_SERVICE, &id.fingerprint[..16], &config.name()?, port);
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default();
    let info = Running { pid: std::process::id(), port, exe };
    write_atomic(&config.home.join("receive.json"), &serde_json::to_vec(&info).expect("serializes"))?;
    log(config, &format!("receiving on port {port}"));
    answer(config, id, listener, || stop.exists());
    let _ = std::fs::remove_file(&stop);
    log(config, "stopped");
    Ok(())
}

/// Receives while pcsend is open.
pub struct Receiver {
    stop: Arc<AtomicBool>,
    _announcement: net::Announcement,
}

impl Receiver {
    pub fn start(config: &Config) -> Result<Receiver> {
        // An older version in the background can have the usual port.
        let listener = net::listen(config.port()?).or_else(|_| net::listen(0))?;
        let port = listener.local_addr().context("cannot receive")?.port();
        config.receives_on(port);
        let id = config.identity()?;
        let _announcement = net::announce(RECEIVE_SERVICE, &id.fingerprint[..16], &config.name()?, port);
        let stop: Arc<AtomicBool> = Arc::default();
        let (config, stopping) = (config.clone(), stop.clone());
        std::thread::spawn(move || answer(&config, id, listener, || stopping.load(Ordering::SeqCst)));
        Ok(Receiver { stop, _announcement })
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Answers paired PCs until it should stop and nothing is arriving any more.
fn answer(config: &Config, id: Identity, listener: TcpListener, stopping: impl Fn() -> bool) {
    let (tx, incoming) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok(c) => {
                    if tx.send(c).is_err() {
                        return;
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(25)),
            }
        }
    });
    let id = Arc::new(id);
    let active = Arc::new(AtomicUsize::new(0));
    loop {
        if stopping() && active.load(Ordering::SeqCst) == 0 {
            return;
        }
        let Ok((sock, addr)) = incoming.recv_timeout(Duration::from_millis(100)) else { continue };
        if !net::allowed(addr.ip()) || active.load(Ordering::SeqCst) >= MAX_CONNECTIONS || stopping() {
            continue;
        }
        active.fetch_add(1, Ordering::SeqCst);
        let (id, active, config) = (id.clone(), active.clone(), config.clone());
        std::thread::spawn(move || {
            struct Done(Arc<AtomicUsize>);
            impl Drop for Done {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::SeqCst);
                }
            }
            let _done = Done(active);
            let result = (|| {
                // Read again each time, so pairing and removing take effect at once.
                let peers = config.peers()?;
                let trust = Trust::Only(peers.iter().map(|p| p.fingerprint.clone()).collect());
                let mut conn = Conn::accept(sock, tls::server(&id, trust)?)?;
                let peer = peers
                    .into_iter()
                    .find(|p| p.fingerprint == conn.peer_fingerprint)
                    .ok_or_else(|| Error::new(Kind::NotPaired, "unknown PC"))?;
                crate::send::handle(&mut conn, &config, &peer).map(|sent| sent.then_some(peer.name))
            })();
            match result {
                Ok(None) => {}
                Ok(Some(name)) => log(&config, &format!("{name} at {addr}: ok")),
                Err(e) => log(&config, &format!("{addr}: {e}")),
            }
        });
    }
}

/// Starts the receiver in the background and waits until it is ready.
pub fn start(config: &Config) -> Result<Running> {
    // Otherwise a program reading our output would wait for the background process too.
    for h in [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()] {
        // SAFETY: only clears a flag on this process's own standard handles.
        unsafe { windows_sys::Win32::Foundation::SetHandleInformation(h as _, 1, 0) };
    }
    let exe = std::env::current_exe().context("cannot find pcsend.exe")?;
    let spawn = |flags: u32| {
        let output = |name| File::create(config.home.join(name));
        Command::new(&exe)
            .args(["receive", "--foreground"])
            .current_dir(&config.home)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(output("receive.error")?)
            .creation_flags(NO_WINDOW | NEW_GROUP | flags)
            .spawn()
    };
    // Leaves the caller's job if allowed, so it survives when that program closes.
    let mut child = spawn(BREAKAWAY).or_else(|_| spawn(0)).context("cannot start the receiver")?;
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end {
        if let Some(r) = running(config)?
            && r.pid == child.id()
        {
            return Ok(r);
        }
        if child.try_wait().is_ok_and(|s| s.is_some()) {
            let why = std::fs::read_to_string(config.home.join("receive.error")).unwrap_or_default();
            return err(Kind::Setup, format!("the receiver stopped: {}", why.trim()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    err(Kind::Setup, "the receiver did not start in time")
}

pub fn stop(config: &Config) -> Result<bool> {
    if running(config)?.is_none() {
        return Ok(false);
    }
    File::create(config.home.join("receive.stop")).context("cannot stop the receiver")?;
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if running(config)?.is_none() {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    err(Kind::Busy, "something is still arriving. The receiver will stop when it finishes")
}

fn powershell(script: &str) -> Option<String> {
    let out = quiet("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", script]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Setup problems that would stop other PCs from connecting.
pub fn warnings() -> Vec<String> {
    let mut list = vec![];
    if net::no_discovery() {
        return list;
    }
    let exe = std::env::current_exe().unwrap_or_default().display().to_string().replace('\'', "''");
    let rule = format!(
        "$r = Get-NetFirewallRule -DisplayName 'pcsend*' -ErrorAction SilentlyContinue; if (-not $r) {{ 'none' }} \
         elseif (($r | Get-NetFirewallApplicationFilter).Program -notcontains '{exe}') {{ 'moved' }} else {{ 'ok' }}"
    );
    match powershell(&rule).as_deref() {
        Some("none") => list.push("Windows Firewall has no rule for pcsend yet. Run `pcsend receive --install` once".into()),
        Some("moved") => list.push("pcsend.exe has moved since it was installed. Run `pcsend receive --install` again".into()),
        _ => {}
    }
    let public = "(Get-NetConnectionProfile | Where-Object { $_.NetworkCategory -eq 'Public' -and $_.InterfaceAlias -notmatch 'vEthernet|Tailscale' }).InterfaceAlias -join ', '";
    if let Some(names) = powershell(public).filter(|n| !n.is_empty()) {
        list.push(format!(
            "{names} is marked as a Public network, so other PCs on it cannot send to this one. If you trust it, set it to Private in Windows Settings > Network & internet"
        ));
    }
    list
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Runs this program again with admin rights. Windows asks the user first.
fn elevate(arg: &str) -> Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};
    let exe = std::env::current_exe().context("cannot find pcsend.exe")?;
    let user = format!("{}\\{}", std::env::var("USERDOMAIN").unwrap_or_default(), std::env::var("USERNAME").unwrap_or_default());
    let (verb, file, args) = (wide("runas"), wide(&exe.display().to_string()), wide(&format!("receive {arg} --user \"{user}\"")));
    // SAFETY: the structure is zeroed as documented, and all strings outlive the call.
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_NOCLOSEPROCESS;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = args.as_ptr();
        if ShellExecuteExW(&mut info) == 0 {
            return err(Kind::Setup, "admin approval was declined or is not possible here");
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        if code != 0 {
            return err(Kind::Setup, "Windows refused the firewall rule or the login task");
        }
    }
    Ok(())
}

pub fn install() -> Result<()> {
    elevate("--install-as-admin")
}

pub fn uninstall() -> Result<()> {
    elevate("--uninstall-as-admin")
}

fn netsh(args: &[&str]) -> bool {
    quiet("netsh").args(["advfirewall", "firewall"]).args(args).stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

fn clear_rules(exe: &str) {
    netsh(&["delete", "rule", "name=pcsend LAN"]);
    netsh(&["delete", "rule", "name=pcsend Tailscale"]);
    // Also removes a blocking rule that Windows adds if its dialog was dismissed.
    netsh(&["delete", "rule", "name=all", "dir=in", &format!("program={exe}")]);
}

pub fn install_as_admin(user: &str) -> Result<()> {
    let exe = std::env::current_exe().context("cannot find pcsend.exe")?.display().to_string();
    clear_rules(&exe);
    let program = format!("program={exe}");
    let rule = |name: &str, from: &str, profile: &str| {
        netsh(&["add", "rule", name, "dir=in", "action=allow", &program, "enable=yes", from, profile])
    };
    if !rule("name=pcsend LAN", "remoteip=localsubnet", "profile=private,domain")
        || !rule("name=pcsend Tailscale", "remoteip=100.64.0.0/10", "profile=any")
    {
        return err(Kind::Setup, "cannot add the firewall rule");
    }
    let xml = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let task = format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="user"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
  </Settings>
  <Actions Context="user"><Exec><Command>{exe}</Command><Arguments>receive</Arguments></Exec></Actions>
</Task>"#,
        user = xml(user),
        exe = xml(&exe),
    );
    let file = std::env::temp_dir().join(format!("pcsend-{}.xml", crate::config::random_hex(8)));
    let bytes: Vec<u8> = [0xFEFF].into_iter().chain(task.encode_utf16()).flat_map(u16::to_le_bytes).collect();
    std::fs::write(&file, bytes).context("cannot write the login task")?;
    let ok = schtasks(&["/create", "/f", "/tn", TASK, "/xml", &file.display().to_string()]);
    let _ = std::fs::remove_file(&file);
    if ok { Ok(()) } else { err(Kind::Setup, "cannot add the login task") }
}

fn schtasks(args: &[&str]) -> bool {
    quiet("schtasks").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn uninstall_as_admin() -> Result<()> {
    clear_rules(&std::env::current_exe().context("cannot find pcsend.exe")?.display().to_string());
    schtasks(&["/delete", "/f", "/tn", TASK]);
    Ok(())
}

pub fn starts_at_login() -> bool {
    schtasks(&["/query", "/tn", TASK])
}

pub fn check_folder(path: &Path) -> Result<std::path::PathBuf> {
    let full = std::path::absolute(path).context("cannot find the folder")?;
    if !full.is_dir() {
        return err(Kind::Usage, format!("{} is not a folder", full.display()));
    }
    if full.parent().is_none() {
        return err(Kind::Usage, "choose a folder, not a whole drive");
    }
    Ok(full)
}
