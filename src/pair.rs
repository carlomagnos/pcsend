//! Pairing two PCs with a short code.
//!
//! SPAKE2 turns the code into a shared key without revealing anything that
//! could be guessed offline. The confirmation covers this TLS session and both
//! certificates, so nobody in the middle can pass it along.

use crate::config::{Config, Identity, Peer, random_hex};
use crate::error::{Error, Kind, Result, err};
use crate::net::{self, Conn, PAIR_SERVICE};
use crate::tls::{self, Trust};
use serde::{Deserialize, Serialize};
use spake2::{Ed25519Group, Identity as SpakeId, Password, Spake2};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, Ordering};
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
    std::env::var("AGENTSEND_PAIR_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(47811)
}

fn lifetime() -> Duration {
    let secs = std::env::var("AGENTSEND_PAIR_SECONDS").ok().and_then(|p| p.parse().ok());
    Duration::from_secs(secs.unwrap_or(120).min(120))
}

pub fn new_code() -> String {
    let mut b = [0u8; 8];
    getrandom::fill(&mut b).expect("Windows random generator failed");
    format!("{:06}", u64::from_le_bytes(b) % 1_000_000)
}

fn mac(key: &[u8], role: &str, binding: &[u8; 32]) -> blake3::Hash {
    let key = blake3::derive_key("agentsend 2026 pairing confirmation v1", key);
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
    config.add_peer(Peer {
        id: fingerprint[..16].to_string(),
        name: crate::paths::clean_pc_name(name),
        fingerprint: fingerprint.to_string(),
        addresses,
    })
}

fn answer(conn: &mut Conn, config: &Config, id: &Identity, code: &str, wrong: &AtomicU32, one: &Mutex<()>) -> Result<Peer> {
    conn.set_timeout(Some(lifetime()))?;
    conn.send(&Hello { name: config.name()? })?;
    let Start(theirs) = conn.recv()?;
    // One guess at a time, so the attempt limit cannot be raced.
    let _guard = one.lock().unwrap();
    if wrong.load(Ordering::SeqCst) >= MAX_ATTEMPTS {
        return err(Kind::Pairing, "too many wrong codes");
    }
    conn.set_timeout(Some(Duration::from_secs(5)))?;
    let (state, mine) = Spake2::<Ed25519Group>::start_b(
        &Password::new(code),
        &SpakeId::new(conn.peer_fingerprint.as_bytes()),
        &SpakeId::new(id.fingerprint.as_bytes()),
    );
    conn.send(&Start(mine))?;
    let confirm: Confirm = conn.recv()?;
    let ok = state.finish(&theirs).is_ok_and(|key| {
        let good = mac(&key, "enter", &conn.binding) == blake3::Hash::from(confirm.mac);
        good && {
            let reply = Confirm {
                mac: *mac(&key, "show", &conn.binding).as_bytes(),
                name: config.name().unwrap_or_default(),
                addresses: my_addresses(config).unwrap_or_default(),
            };
            conn.send(&Verdict::Paired(reply)).is_ok()
        }
    });
    if !ok {
        wrong.fetch_add(1, Ordering::SeqCst);
        let _ = conn.send(&Verdict::WrongCode);
        conn.linger();
        return err(Kind::Pairing, "wrong code");
    }
    save(config, &conn.peer_fingerprint, &confirm.name, confirm.addresses)
}

/// Shows a code through `show` and waits for the other PC to enter it.
/// `wait` gets the time left again and again, and ends the wait by returning false.
pub fn host(config: &Config, show: impl FnOnce(&str), mut wait: impl FnMut(Duration) -> bool) -> Result<Peer> {
    let id = Arc::new(config.identity()?);
    let tls = tls::server(&id, Trust::Anyone)?;
    let listener = net::listen(port())?;
    listener.set_nonblocking(true).map_err(|e| Error::new(Kind::Setup, e.to_string()))?;
    let _announcement = net::announce(PAIR_SERVICE, &random_hex(8), &config.name()?, port());
    let code = new_code();
    show(&code);

    let (tx, rx) = mpsc::channel();
    let wrong = Arc::new(AtomicU32::new(0));
    let one = Arc::new(Mutex::new(()));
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
            let (wrong, one) = (wrong.clone(), one.clone());
            let config = Config { home: config.home.clone() };
            std::thread::spawn(move || {
                let result = Conn::accept(sock, tls).and_then(|mut c| answer(&mut c, &config, &id, &code, &wrong, &one));
                let _ = tx.send(result);
            });
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(peer)) => return Ok(peer),
            Ok(Err(_)) => open -= 1,
            Err(_) => {}
        }
        if wrong.load(Ordering::SeqCst) >= MAX_ATTEMPTS {
            return err(Kind::Pairing, "3 wrong codes were entered. Run `agentsend pair` again for a new code");
        }
    }
    err(Kind::Pairing, "nobody entered the code in time")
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
        // One PC can answer on several addresses.
        if hosts.iter().all(|(_, c)| c.peer_fingerprint != conn.peer_fingerprint) {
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
        return err(
            Kind::DeviceOffline,
            "no PC is showing a code. Run `agentsend pair` there first, or give its address with --address <ip>",
        );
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
