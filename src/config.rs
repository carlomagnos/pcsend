//! Settings, this PC's identity and the list of paired PCs.

use crate::error::{Context, Error, Kind, Result, err};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};

pub const DEFAULT_PORT: u16 = 47810;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Settings {
    pub name: Option<String>,
    /// Where files that others send arrive.
    pub inbox: Option<PathBuf>,
    pub port: Option<u16>,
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
pub struct Live {
    identity: Identity,
    peers: Mutex<Vec<Peer>>,
    /// Where this PC receives. Another program can have the usual port.
    port: AtomicU16,
}

#[derive(Clone)]
pub struct Config {
    pub home: PathBuf,
    /// Without it, the key and the paired PCs are on disk, as in older versions.
    pub live: Option<Arc<Live>>,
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
        Config { home, live: None }
    }

    /// The same settings, with a new key and no paired PCs, only in memory.
    pub fn temporary(&self) -> Result<Config> {
        let live = Live { identity: new_identity()?, peers: Mutex::default(), port: AtomicU16::new(self.port()?) };
        Ok(Config { home: self.home.clone(), live: Some(live.into()) })
    }

    pub fn receives_on(&self, port: u16) {
        if let Some(l) = &self.live {
            l.port.store(port, Ordering::SeqCst);
        }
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
        if let Some(l) = &self.live {
            return Ok(l.port.load(Ordering::SeqCst));
        }
        Ok(self.settings()?.port.unwrap_or(DEFAULT_PORT))
    }

    pub fn peers(&self) -> Result<Vec<Peer>> {
        if let Some(l) = &self.live {
            return Ok(l.peers.lock().unwrap().clone());
        }
        self.load("peers.json")
    }

    /// Changes the list as one step. Otherwise two programs could undo each
    /// other's change, and bring back a PC that was just removed.
    fn change_peers<T>(&self, change: impl FnOnce(&mut Vec<Peer>) -> T) -> Result<T> {
        if let Some(l) = &self.live {
            return Ok(change(&mut l.peers.lock().unwrap()));
        }
        let lock = std::fs::File::options().create(true).truncate(false).write(true).open(self.home.join("peers.lock"));
        let lock = lock.context("cannot lock the list of PCs")?;
        lock.lock().context("cannot lock the list of PCs")?;
        let old = self.peers()?;
        let mut new = old.clone();
        let result = change(&mut new);
        if new != old {
            self.save("peers.json", &new)?;
        }
        Ok(result)
    }

    pub fn add_peer(&self, mut peer: Peer) -> Result<Peer> {
        self.change_peers(|peers| {
            // A PC that closed without saying so comes back with another key.
            let back = |p: &Peer| self.live.is_some() && p.name == peer.name && ips(p).iter().any(|ip| ips(&peer).contains(ip));
            peers.retain(|p| p.id != peer.id && !back(p));
            let base = peer.name.clone();
            let mut n = 2;
            while peers.iter().any(|p| p.name == peer.name) {
                peer.name = format!("{base}-{n}");
                n += 1;
            }
            peers.push(peer.clone());
            peer
        })
    }

    pub fn remove_peer(&self, id: &str) -> Result<()> {
        self.change_peers(|peers| peers.retain(|p| p.id != id))
    }

    pub fn find_peer(&self, wanted: &str) -> Result<Peer> {
        let peers = self.peers()?;
        let lower = wanted.to_lowercase();
        match peers.iter().find(|p| p.name.to_lowercase() == lower || p.id == lower) {
            Some(p) => Ok(p.clone()),
            None => {
                let names: Vec<_> = peers.iter().map(|p| p.name.as_str()).collect();
                let known = if names.is_empty() { "none".into() } else { names.join(", ") };
                err(Kind::NotPaired, format!("{wanted:?} is not paired. Paired PCs: {known}"))
            }
        }
    }

    /// Moves an address that worked to the front.
    pub fn remember_address(&self, id: &str, address: &str) -> Result<()> {
        if self.peers()?.iter().any(|p| p.id == id && p.addresses.first().map(String::as_str) == Some(address)) {
            return Ok(());
        }
        self.change_peers(|peers| {
            if let Some(p) = peers.iter_mut().find(|p| p.id == id) {
                p.addresses.retain(|a| a != address);
                p.addresses.insert(0, address.into());
                p.addresses.truncate(8);
            }
        })
    }

    /// Loads this PC's key, creating it on first use.
    pub fn identity(&self) -> Result<Identity> {
        if let Some(l) = &self.live {
            return Ok(l.identity.clone());
        }
        let (cert_path, key_path) = (self.home.join("cert.der"), self.home.join("key.dpapi"));
        if !key_path.exists() {
            let new = new_identity()?;
            write_atomic(&cert_path, &new.cert)?;
            write_atomic(&key_path, &dpapi(&new.key, true)?)?;
        }
        let cert = std::fs::read(&cert_path).context("cannot read this PC's certificate")?;
        let key = dpapi(&std::fs::read(&key_path).context("cannot read this PC's key")?, false)?;
        Ok(Identity { fingerprint: fingerprint(&cert), cert, key })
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

/// Encrypts or decrypts with a key only the current Windows user has.
fn dpapi(data: &[u8], protect: bool) -> Result<Vec<u8>> {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::*;
    let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
    // SAFETY: both blobs outlive the call; Windows allocates `out`, which is copied and then freed.
    unsafe {
        let ok = if protect {
            CryptProtectData(&input, null(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, null_mut(), null(), null(), null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        if ok == 0 {
            let e = std::io::Error::last_os_error();
            return err(Kind::Setup, format!("Windows could not protect or read this PC's key: {e}"));
        }
        let result = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as _);
        Ok(result)
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("Windows random generator failed");
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_to_the_list_of_pcs_are_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().into());
        let peer = |n: usize| Peer { id: format!("id{n}"), name: "pc".into(), fingerprint: String::new(), addresses: vec![] };
        config.add_peer(peer(99)).unwrap();
        std::thread::scope(|s| {
            for n in 0..8 {
                let config = &config;
                s.spawn(move || config.add_peer(peer(n)).unwrap());
                s.spawn(move || config.remember_address("id99", &format!("10.0.0.{n}:1")).unwrap());
            }
            s.spawn(|| config.remove_peer("id99").unwrap());
        });
        let mut ids: Vec<String> = config.peers().unwrap().into_iter().map(|p| p.id).collect();
        ids.sort();
        assert_eq!(ids, (0..8).map(|n| format!("id{n}")).collect::<Vec<_>>());
    }
}
