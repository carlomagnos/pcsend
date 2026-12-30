//! Settings, and this PC's key and paired PCs, which are only in memory.

use crate::error::{Context, Error, Kind, Result, err};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

pub const DEFAULT_PORT: u16 = 47810;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    pub name: Option<String>,
    /// Where files that others send arrive.
    pub inbox: Option<PathBuf>,
    pub port: Option<u16>,
    /// The window does not accept files.
    #[serde(default)]
    pub send_only: bool,
    /// The window goes next to the clock when it is closed or minimized.
    #[serde(default)]
    pub tray: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Peer {
    pub id: String,
    pub name: String,
    pub fingerprint: String,
    /// `ip:port`, the address that worked last comes first.
    pub addresses: Vec<String>,
}

#[derive(Clone)]
pub struct Identity {
    pub cert: Vec<u8>,
    pub key: Vec<u8>,
    pub fingerprint: String,
}

/// What is forgotten when pcsend closes.
#[derive(Default)]
struct Live {
    identity: OnceLock<Identity>,
    peers: Mutex<Vec<Peer>>,
    /// Where this PC receives, once it does. Another program can have the usual port.
    port: AtomicU16,
    /// What PCs are sending here now.
    coming: Mutex<Vec<Coming>>,
    /// Files that others send are refused.
    send_only: AtomicBool,
}

/// Something that a PC is sending here.
#[derive(Clone)]
pub struct Coming {
    /// Id of the PC.
    pub from: String,
    pub got: Arc<AtomicU64>,
    pub total: u64,
}

/// Ends when the transfer does, however that happens.
pub struct Arriving(Config, Arc<AtomicU64>);

impl Drop for Arriving {
    fn drop(&mut self) {
        self.0.live.coming.lock().unwrap().retain(|c| !Arc::ptr_eq(&c.got, &self.1));
    }
}

#[derive(Clone)]
pub struct Config {
    pub home: PathBuf,
    live: Arc<Live>,
}

fn new_identity() -> Result<Identity> {
    let fail = |e: rcgen::Error| Error::new(Kind::Internal, format!("cannot create key: {e}"));
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).map_err(fail)?;
    let cert = rcgen::CertificateParams::new(vec!["pcsend".to_string()]).and_then(|p| p.self_signed(&key)).map_err(fail)?;
    let cert = cert.der().to_vec();
    Ok(Identity { fingerprint: fingerprint(&cert), cert, key: key.serialize_der() })
}

/// The IP addresses of a PC, without ports.
fn ips(p: &Peer) -> Vec<&str> {
    p.addresses.iter().filter_map(|a| a.rsplit_once(':')).map(|(ip, _)| ip).collect()
}

pub fn fingerprint(cert: &[u8]) -> String {
    blake3::hash(cert).to_hex().to_string()
}

pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp{}-{n}", std::process::id()));
    let done = std::fs::write(&tmp, data).and_then(|_| std::fs::rename(&tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    done.context(format!("cannot write {}", path.display()))
}

impl Config {
    pub fn open() -> Result<Self> {
        let home = match std::env::var_os("PCSEND_HOME") {
            Some(h) => PathBuf::from(h),
            None => PathBuf::from(std::env::var_os("USERPROFILE").ok_or_else(|| Error::new(Kind::Setup, "USERPROFILE is not set"))?)
                .join(".pcsend"),
        };
        std::fs::create_dir_all(&home).context(format!("cannot create {}", home.display()))?;
        Ok(Config::at(home))
    }

    pub fn at(home: PathBuf) -> Config {
        Config { home, live: Arc::default() }
    }

    pub fn coming(&self) -> Vec<Coming> {
        self.live.coming.lock().unwrap().clone()
    }

    /// Shows a transfer as coming until the result is dropped.
    pub fn arriving(&self, from: &str, got: &Arc<AtomicU64>, total: u64) -> Arriving {
        self.live.coming.lock().unwrap().push(Coming { from: from.into(), got: got.clone(), total });
        Arriving(self.clone(), got.clone())
    }

    pub fn set_send_only(&self, on: bool) {
        self.live.send_only.store(on, Ordering::SeqCst);
    }

    pub fn send_only(&self) -> bool {
        self.live.send_only.load(Ordering::SeqCst)
    }

    pub fn receives_on(&self, port: u16) {
        self.live.port.store(port, Ordering::SeqCst);
    }

    fn load<T: DeserializeOwned + Default>(&self, file: &str) -> Result<T> {
        let path = self.home.join(file);
        match std::fs::read(&path) {
            Ok(data) => serde_json::from_slice(&data).map_err(|e| Error::new(Kind::Setup, format!("{} is damaged: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            Err(e) => Err(e).context(format!("cannot read {}", path.display())),
        }
    }

    fn save<T: Serialize>(&self, file: &str, value: &T) -> Result<()> {
        let data = serde_json::to_vec_pretty(value).expect("settings always serialize");
        write_atomic(&self.home.join(file), &data)
    }

    pub fn settings(&self) -> Result<Settings> {
        self.load("settings.json")
    }

    pub fn save_settings(&self, s: &Settings) -> Result<()> {
        self.save("settings.json", s)
    }

    pub fn name(&self) -> Result<String> {
        let name = self.settings()?.name.or_else(|| std::env::var("COMPUTERNAME").ok()).unwrap_or_default();
        Ok(crate::paths::clean_pc_name(&name))
    }

    pub fn inbox(&self) -> Result<PathBuf> {
        if let Some(p) = self.settings()?.inbox {
            return Ok(p);
        }
        // Tests and extra setups keep everything in their own folder.
        if std::env::var_os("PCSEND_HOME").is_some() {
            return Ok(self.home.join("inbox"));
        }
        downloads()
    }

    pub fn port(&self) -> Result<u16> {
        match self.live.port.load(Ordering::SeqCst) {
            0 => Ok(self.settings()?.port.unwrap_or(DEFAULT_PORT)),
            port => Ok(port),
        }
    }

    pub fn peers(&self) -> Vec<Peer> {
        self.live.peers.lock().unwrap().clone()
    }

    pub fn add_peer(&self, mut peer: Peer) -> Peer {
        let mut peers = self.live.peers.lock().unwrap();
        // A PC that closed without saying so comes back with another key.
        let back = |p: &Peer| p.name == peer.name && ips(p).iter().any(|ip| ips(&peer).contains(ip));
        peers.retain(|p| p.id != peer.id && !back(p));
        let base = peer.name.clone();
        let mut n = 2;
        while peers.iter().any(|p| p.name == peer.name) {
            peer.name = format!("{base}-{n}");
            n += 1;
        }
        peers.push(peer.clone());
        peer
    }

    pub fn remove_peer(&self, id: &str) {
        self.live.peers.lock().unwrap().retain(|p| p.id != id);
    }

    pub fn find_peer(&self, wanted: &str) -> Result<Peer> {
        let peers = self.peers();
        let lower = wanted.to_lowercase();
        match peers.iter().find(|p| p.name.to_lowercase() == lower || p.id == lower) {
            Some(p) => Ok(p.clone()),
            None => {
                let names: Vec<_> = peers.iter().map(|p| p.name.as_str()).collect();
                let known = if names.is_empty() { "none".into() } else { names.join(", ") };
                err(Kind::NotPaired, format!("{wanted:?} is not connected. Connected PCs: {known}. To pair, press p in pcsend on both"))
            }
        }
    }

    /// Moves an address that worked to the front.
    pub fn remember_address(&self, id: &str, address: &str) {
        if let Some(p) = self.live.peers.lock().unwrap().iter_mut().find(|p| p.id == id) {
            p.addresses.retain(|a| a != address);
            p.addresses.insert(0, address.into());
            p.addresses.truncate(8);
        }
    }

    /// This PC's key, made when it is first needed.
    pub fn identity(&self) -> Result<Identity> {
        if let Some(id) = self.live.identity.get() {
            return Ok(id.clone());
        }
        let new = new_identity()?;
        Ok(self.live.identity.get_or_init(|| new).clone())
    }
}

/// The Downloads folder, also when it was moved to another drive.
pub fn downloads() -> Result<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath};
    let mut text = std::ptr::null_mut();
    // SAFETY: Windows returns a null-terminated string, which is copied and then freed.
    let found = unsafe {
        let ok = SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut text) == 0 && !text.is_null();
        let path = ok.then(|| {
            let length = (0..).take_while(|&i| *text.add(i) != 0).count();
            PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(text, length)))
        });
        CoTaskMemFree(text as _);
        path
    };
    found.ok_or_else(|| Error::new(Kind::Setup, "Windows does not say where Downloads is. Choose a folder in settings"))
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("Windows random generator failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}
