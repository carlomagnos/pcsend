//! Pairing two PCs with a short code.
//!
//! SPAKE2 turns the code into a shared key without revealing anything that
//! could be guessed offline. The confirmation covers this TLS session and both
//! certificates, so nobody in the middle can pass it along.

use crate::config::{Config, Identity, Peer, random_hex};
use crate::error::{Error, Kind, Result, err};
use crate::net::{self, Conn, PAIR_SERVICE};
use crate::proto::Request;
use crate::tls::{self, Trust};
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

const MAX_ATTEMPTS: u32 = 3;

#[derive(Serialize, Deserialize)]
struct Hello {
    name: String,
}

#[derive(Serialize, Deserialize)]
struct Start(Vec<u8>);

#[derive(Serialize, Deserialize)]
struct Confirm {
    mac: [u8; 32],
    name: String,
    addresses: Vec<String>,
}

#[derive(Serialize, Deserialize)]
enum Verdict {
    Paired(Confirm),
    WrongCode,
}

fn port() -> u16 {
    // Tests stay away from a pcsend that is open.
    std::env::var("PCSEND_PAIR_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(if cfg!(test) { 47891 } else { 47811 })
}

fn lifetime() -> Duration {
    let secs = std::env::var("PCSEND_PAIR_SECONDS").ok().and_then(|p| p.parse().ok());
    Duration::from_secs(secs.unwrap_or(120).min(120))
}

/// A code that is shown to pair with, by a PC or a phone. It works once and allows three tries.
pub struct Code {
    pub digits: String,
    /// Tries that are left.
    tries: Mutex<u32>,
}

impl Code {
    #[allow(clippy::new_without_default)] // Each one is different.
    pub fn new() -> Code {
        let mut b = [0u8; 8];
        getrandom::fill(&mut b).expect("Windows random generator failed");
        Code { digits: format!("{:06}", u64::from_le_bytes(b) % 1_000_000), tries: Mutex::new(MAX_ATTEMPTS) }
    }

    pub fn works(&self) -> bool {
        *self.tries.lock().unwrap() > 0
    }

    /// Runs one attempt, which returns something if the code was right. `None` if no tries are left.
    /// They run one at a time, so the limit cannot be raced.
    pub fn attempt<T>(&self, check: impl FnOnce() -> Option<T>) -> Option<Option<T>> {
        let mut tries = self.tries.lock().unwrap();
        if *tries == 0 {
            return None;
        }
        let result = check();
        *tries = if result.is_some() { 0 } else { *tries - 1 };
        Some(result)
    }
}

fn mac(key: &[u8], role: &str, binding: &[u8; 32]) -> blake3::Hash {
    let key = blake3::derive_key("pcsend 2026 pairing confirmation v1", key);
    let mut h = blake3::Hasher::new_keyed(&key);
    h.update(role.as_bytes()).update(binding);
    h.finalize()
}

fn my_addresses(config: &Config) -> Result<Vec<String>> {
    let port = config.port()?;
    let mut list: Vec<String> = net::local_addresses().iter().map(|ip| format!("{ip}:{port}")).collect();
    if net::no_discovery() {
        list = vec![format!("127.0.0.1:{port}")];
    }
    Ok(list)
}

fn save(config: &Config, fingerprint: &str, name: &str, addresses: Vec<String>) -> Result<Peer> {
    let addresses = addresses.into_iter().filter(|a| a.parse::<SocketAddr>().is_ok_and(|a| net::allowed(a.ip()))).take(8).collect();
    Ok(config.add_peer(Peer {
        id: fingerprint[..16].to_string(),
        name: crate::paths::clean_pc_name(name),
        fingerprint: fingerprint.to_string(),
        addresses,
    }))
}

fn answer(conn: &mut Conn, config: &Config, id: &Identity, code: &Code) -> Result<Peer> {
    conn.set_timeout(Some(lifetime()))?;
    conn.send(&Hello { name: config.name()? })?;
    let Start(theirs) = conn.recv()?;
    let mut talk = || {
        conn.set_timeout(Some(Duration::from_secs(5))).ok()?;
        let (state, mine) = Spake2::<Ed25519Group>::start_b(
            &Password::new(&code.digits),
            &SpakeId::new(conn.peer_fingerprint.as_bytes()),
            &SpakeId::new(id.fingerprint.as_bytes()),
        );
        conn.send(&Start(mine)).ok()?;
        let confirm: Confirm = conn.recv().ok()?;
        let key = state.finish(&theirs).ok()?;
        if mac(&key, "enter", &conn.binding) != blake3::Hash::from(confirm.mac) {
            return None;
        }
        let reply = Confirm {
            mac: *mac(&key, "show", &conn.binding).as_bytes(),
            name: config.name().unwrap_or_default(),
            addresses: my_addresses(config).unwrap_or_default(),
        };
        conn.send(&Verdict::Paired(reply)).ok()?;
        Some(confirm)
    };
    match code.attempt(&mut talk) {
        None => err(Kind::Pairing, "too many wrong codes"),
        Some(Some(confirm)) => save(config, &conn.peer_fingerprint, &confirm.name, confirm.addresses),
        Some(None) => {
            let _ = conn.send(&Verdict::WrongCode);
            conn.linger();
            err(Kind::Pairing, "wrong code")
        }
    }
}

/// Waits for another PC to enter the code.
/// `wait` gets the time left again and again, and ends the wait by returning false.
pub fn host(config: &Config, code: &Arc<Code>, mut wait: impl FnMut(Duration) -> bool) -> Result<Peer> {
    let id = Arc::new(config.identity()?);
    let tls = tls::server(&id, Trust::Anyone)?;
    let listener = net::listen(port())?;
    listener.set_nonblocking(true).map_err(|e| Error::new(Kind::Setup, e.to_string()))?;
    let _announcement = net::announce(PAIR_SERVICE, &random_hex(8), &config.name()?, port());

    let (tx, rx) = mpsc::channel();
    let end = Instant::now() + lifetime();
    let mut open = 0;
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        if !wait(left) {
            return err(Kind::Pairing, "stopped");
        }
        if let Ok((sock, addr)) = listener.accept()
            && net::allowed(addr.ip())
            && open < 32
        {
            open += 1;
            let (tx, tls, id, code) = (tx.clone(), tls.clone(), id.clone(), code.clone());
            let config = config.clone();
            std::thread::spawn(move || {
                let result = Conn::accept(sock, tls).and_then(|mut c| answer(&mut c, &config, &id, &code));
                let _ = tx.send(result);
            });
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(peer)) => return Ok(peer),
            Ok(Err(_)) => open -= 1,
            Err(_) => {}
        }
        if open == 0 && !code.works() {
            return err(Kind::Pairing, "3 wrong codes were entered. Run `pcsend pair` again for a new code");
        }
    }
    err(Kind::Pairing, "nobody entered the code in time")
}

/// Tells a PC that this one forgets it.
fn tell(config: &Config, peer: &Peer) -> Result<()> {
    let tls = tls::client(&config.identity()?, Trust::Only(vec![peer.fingerprint.clone()]))?;
    let addresses = peer.addresses.iter().filter_map(|a| a.parse().ok()).filter(|a: &SocketAddr| net::allowed(a.ip())).collect();
    if let Some((_, mut conn)) = net::race(addresses, tls, Duration::from_millis(700), true).0.pop() {
        conn.send(&Request::Bye)?;
        conn.linger();
    }
    Ok(())
}

/// Forgets a PC, and tells it so without waiting for that.
pub fn part(config: &Config, peer: &Peer) {
    config.remove_peer(&peer.id);
    let (config, peer) = (config.clone(), peer.clone());
    std::thread::spawn(move || tell(&config, &peer));
}

/// Forgets every PC, just before pcsend closes. Those that do not answer quickly show this PC as offline.
pub fn leave(config: &Config) {
    let peers = config.peers();
    let (tx, rx) = mpsc::channel();
    for peer in peers {
        config.remove_peer(&peer.id);
        let (config, tx) = (config.clone(), tx.clone());
        std::thread::spawn(move || {
            let _ = tell(&config, &peer);
            let _ = tx.send(());
        });
    }
    drop(tx);
    let end = Instant::now() + Duration::from_millis(1500);
    while end.checked_duration_since(Instant::now()).is_some_and(|left| rx.recv_timeout(left).is_ok()) {}
}

/// Also says goodbye when the window is closed or Windows shuts down.
pub fn leave_with_the_window(config: &Config) {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    static OPEN: std::sync::OnceLock<Config> = std::sync::OnceLock::new();
    unsafe extern "system" fn closing(_: u32) -> i32 {
        if let Some(c) = OPEN.get() {
            leave(c);
        }
        // Windows then ends the program, as usual.
        0
    }
    let _ = OPEN.set(config.clone());
    // SAFETY: the function stays valid while the program runs. Windows calls it on its own thread.
    unsafe { SetConsoleCtrlHandler(Some(closing), 1) };
}

/// Enters a code shown on the other PC.
pub fn join(config: &Config, code: &str, address: Option<&str>, with: Option<&str>) -> Result<Peer> {
    let code: String = code.chars().filter(|c| !c.is_whitespace() && *c != '-').collect();
    if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
        return err(Kind::Usage, "the code has 6 digits");
    }
    let id = config.identity()?;
    let tls = tls::client(&id, Trust::Anyone)?;
    let addrs = match address {
        Some(a) => vec![net::parse_address(a, port())?],
        None => {
            let tail = std::thread::spawn(net::tailscale_peers);
            let mut list = net::browse(PAIR_SERVICE, None, Duration::from_secs(3));
            let tail = tail.join().unwrap_or_default();
            list.extend(tail.into_iter().map(|ip| SocketAddr::new(ip.into(), port())));
            list
        }
    };
    let (found, _) = net::race(addrs, tls, Duration::from_millis(2500), false);
    let mut hosts: Vec<(String, Conn)> = vec![];
    for (_, mut conn) in found {
        conn.set_timeout(Some(Duration::from_secs(10)))?;
        let Ok(hello) = conn.recv::<Hello>() else { continue };
        let name = crate::paths::clean_pc_name(&hello.name);
        // One PC can answer on several addresses. This one may be showing a code too.
        if conn.peer_fingerprint != id.fingerprint && hosts.iter().all(|(_, c)| c.peer_fingerprint != conn.peer_fingerprint) {
            hosts.push((name, conn));
        }
    }
    if let Some(w) = with {
        hosts.retain(|(n, _)| n.eq_ignore_ascii_case(w));
    }
    if hosts.len() > 1 {
        let names: Vec<_> = hosts.iter().map(|(n, _)| n.as_str()).collect();
        return err(Kind::Pairing, format!("several PCs are pairing: {}. Choose one with --with <name>", names.join(", ")));
    }
    let Some((_, mut conn)) = hosts.pop() else {
        return err(Kind::DeviceOffline, "no PC is showing a code. Run `pcsend pair` there first, or give its address with --address <ip>");
    };
    let (state, mine) = Spake2::<Ed25519Group>::start_a(
        &Password::new(&code),
        &SpakeId::new(id.fingerprint.as_bytes()),
        &SpakeId::new(conn.peer_fingerprint.as_bytes()),
    );
    conn.send(&Start(mine))?;
    let Start(theirs) = conn.recv()?;
    let key = state.finish(&theirs).map_err(|_| Error::new(Kind::Pairing, "pairing failed"))?;
    conn.send(&Confirm { mac: *mac(&key, "enter", &conn.binding).as_bytes(), name: config.name()?, addresses: my_addresses(config)? })?;
    match conn.recv()? {
        Verdict::Paired(c) if mac(&key, "show", &conn.binding) == blake3::Hash::from(c.mac) => {
            save(config, &conn.peer_fingerprint, &c.name, c.addresses)
        }
        _ => err(Kind::Pairing, "wrong code"),
    }
}
