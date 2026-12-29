//! Receiving while pcsend is open, and the firewall rule.

use crate::config::{Config, Identity};
use crate::error::{Context, Error, Kind, Result, err};
use crate::net::{self, Conn, RECEIVE_SERVICE};
use crate::tls::{self, Trust};
use std::fs::File;
use std::net::TcpListener;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

const NO_WINDOW: u32 = 0x0800_0000;
const TASK: &str = "pcsend";
const MAX_CONNECTIONS: usize = 16;

/// A command that never opens a console window.
pub fn quiet(program: &str) -> Command {
    let mut c = Command::new(program);
    c.creation_flags(NO_WINDOW).stdin(Stdio::null());
    c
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

/// Receives while pcsend is open.
pub struct Receiver {
    stop: Arc<AtomicBool>,
    _announcement: net::Announcement,
}

impl Receiver {
    pub fn start(config: &Config) -> Result<Receiver> {
        // Another program can have the usual port.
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
                let peers = config.peers();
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

fn powershell(script: &str) -> Option<String> {
    let out = quiet("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", script]).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// True if the firewall has a rule for the program in this folder, or it is unknown.
pub fn allowed() -> bool {
    if net::no_discovery() {
        return true;
    }
    let exe = std::env::current_exe().unwrap_or_default().display().to_string().replace('\'', "''");
    let rule = format!(
        "if ((Get-NetFirewallRule -DisplayName 'pcsend*' -ErrorAction SilentlyContinue | Get-NetFirewallApplicationFilter).Program \
         -contains '{exe}') {{ 'yes' }} else {{ 'no' }}"
    );
    powershell(&rule).as_deref() != Some("no")
}

/// Explains a network that Windows treats as public, because other PCs cannot connect over it.
pub fn public_network() -> Option<String> {
    if net::no_discovery() {
        return None;
    }
    let public = "(Get-NetConnectionProfile | Where-Object { $_.NetworkCategory -eq 'Public' -and $_.InterfaceAlias -notmatch 'vEthernet|Tailscale' }).InterfaceAlias -join ', '";
    powershell(public).filter(|n| !n.is_empty()).map(|names| {
        format!(
            "{names} is marked as a Public network, so other PCs on it cannot send to this one. If you trust it, set it to Private in Windows Settings > Network & internet"
        )
    })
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
    let (verb, file, args) = (wide("runas"), wide(&exe.display().to_string()), wide(&format!("firewall {arg}")));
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
            return err(Kind::Setup, "Windows refused the change");
        }
    }
    Ok(())
}

/// The program with the window, if it is in the same folder.
pub fn window() -> Option<std::path::PathBuf> {
    Some(std::env::current_exe().ok()?.with_file_name("pcsend-app.exe")).filter(|p| p.is_file())
}

/// Opens the app in a new window.
pub fn open_window() -> Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let exe = window().map_or_else(std::env::current_exe, Ok).context("cannot find pcsend.exe")?;
    let exe = wide(&exe.display().to_string());
    let none = std::ptr::null();
    // SAFETY: the string ends with a zero and outlives the call.
    let code = unsafe { ShellExecuteW(std::ptr::null_mut(), none, exe.as_ptr(), none, none, SW_SHOWNORMAL) } as usize;
    if code > 32 { Ok(()) } else { err(Kind::Setup, "cannot open the pcsend window") }
}

pub fn allow() -> Result<()> {
    elevate("--allow-as-admin")
}

pub fn disallow() -> Result<()> {
    elevate("--remove-as-admin")
}

/// Stops an older version from starting at login.
pub fn forget_login() -> Result<()> {
    elevate("--forget-login-as-admin")
}

fn netsh(args: &[&str]) -> bool {
    quiet("netsh").args(["advfirewall", "firewall"]).args(args).stdout(Stdio::null()).status().is_ok_and(|s| s.success())
}

/// The programs that receive: the commands with the terminal app, and the window.
fn programs() -> Result<Vec<String>> {
    let exe = std::env::current_exe().context("cannot find pcsend.exe")?;
    let all = ["pcsend.exe", "pcsend-app.exe"].map(|n| exe.with_file_name(n));
    Ok(all.into_iter().filter(|p| p.is_file()).map(|p| p.display().to_string()).collect())
}

fn clear_rules(programs: &[String]) {
    netsh(&["delete", "rule", "name=pcsend LAN"]);
    netsh(&["delete", "rule", "name=pcsend Tailscale"]);
    // Also removes a blocking rule that Windows adds if its dialog was dismissed.
    for exe in programs {
        netsh(&["delete", "rule", "name=all", "dir=in", &format!("program={exe}")]);
    }
}

pub fn allow_as_admin() -> Result<()> {
    let programs = programs()?;
    clear_rules(&programs);
    for exe in programs {
        let program = format!("program={exe}");
        let rule = |name: &str, from: &str, profile: &str| {
            netsh(&["add", "rule", name, "dir=in", "action=allow", &program, "enable=yes", from, profile])
        };
        if !rule("name=pcsend LAN", "remoteip=localsubnet", "profile=private,domain")
            || !rule("name=pcsend Tailscale", "remoteip=100.64.0.0/10", "profile=any")
        {
            return err(Kind::Setup, "cannot add the firewall rule");
        }
    }
    // Older versions started at login.
    if starts_at_login() { forget_login_as_admin() } else { Ok(()) }
}

fn schtasks(args: &[&str]) -> bool {
    quiet("schtasks").args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
}

pub fn disallow_as_admin() -> Result<()> {
    clear_rules(&programs()?);
    Ok(())
}

pub fn forget_login_as_admin() -> Result<()> {
    if schtasks(&["/delete", "/f", "/tn", TASK]) { Ok(()) } else { err(Kind::Setup, "cannot remove the login task") }
}

/// True if an older version still starts at login.
pub fn starts_at_login() -> bool {
    schtasks(&["/query", "/tn", TASK])
}

/// Saves what arrives in this folder from now on.
pub fn save_to(config: &Config, folder: &Path) -> Result<std::path::PathBuf> {
    let full = check_folder(folder)?;
    // Finds out now if Windows allows it.
    crate::staging::create(&full, "try")?;
    crate::staging::tidy(&full, "try");
    let mut settings = config.settings()?;
    settings.inbox = (crate::config::downloads().ok().as_ref() != Some(&full)).then(|| full.clone());
    config.save_settings(&settings)?;
    Ok(full)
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
