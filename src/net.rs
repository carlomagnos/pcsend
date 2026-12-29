//! Encrypted connections, and finding a paired PC on the LAN or Tailscale.

use crate::config::{Config, Identity, Peer, fingerprint};
use crate::error::{Error, Kind, Result, err};
use crate::tls::{self, Trust};
use mdns_sd::{IfKind, ServiceDaemon, ServiceEvent, ServiceInfo};
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, ServerConfig, ServerConnection, StreamOwned};
use serde::{Serialize, de::DeserializeOwned};
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

pub const RECEIVE_SERVICE: &str = "_pcsend._tcp.local.";
pub const PAIR_SERVICE: &str = "_pcsend-pair._tcp.local.";
const MAX_FRAME: usize = 512 << 20;
/// Messages longer than this are compressed.
const PACK_ABOVE: usize = 4 << 10;
const WRITE_BUFFER: usize = 256 << 10;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// Reads the socket in large blocks. The TLS library asks for 4 KB at a time.
struct Socket {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Read for Socket {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Write for Socket {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.writer.write(buf)
    }
    fn write_vectored(&mut self, bufs: &[std::io::IoSlice]) -> std::io::Result<usize> {
        self.writer.write_vectored(bufs)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

pub enum Frame {
    Message(Vec<u8>),
    Data(Vec<u8>),
}

/// One encrypted connection carrying length-prefixed messages and raw data.
pub struct Conn {
    stream: BufReader<Box<dyn Stream>>,
    sock: TcpStream,
    out: Vec<u8>,
    pub peer_fingerprint: String,
    /// The same secret value on both ends of this TLS session, and only there.
    pub binding: [u8; 32],
    pub sent: u64,
    /// Counts file data as it arrives.
    pub got: Arc<AtomicU64>,
}

fn lost(e: std::io::Error) -> Error {
    let text = e.to_string().to_lowercase();
    if e.kind() == ErrorKind::InvalidData && (text.contains("certificate") || text.contains("accessdenied")) {
        return Error::new(Kind::NotPaired, "the other PC does not know this PC. Pair them again");
    }
    Error::new(Kind::Interrupted, format!("connection lost: {e}"))
}

macro_rules! finish_handshake {
    ($tls:expr, $sock:expr) => {{
        let (mut tls, mut sock) = ($tls, $sock);
        sock.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).and_then(|_| sock.set_write_timeout(Some(HANDSHAKE_TIMEOUT))).map_err(lost)?;
        while tls.is_handshaking() {
            tls.complete_io(&mut sock).map_err(lost)?;
        }
        sock.set_read_timeout(None).and_then(|_| sock.set_write_timeout(None)).map_err(lost)?;
        let cert = tls.peer_certificates().and_then(|c| c.first());
        let peer_fingerprint = fingerprint(cert.ok_or_else(|| Error::new(Kind::NotPaired, "no certificate"))?);
        let binding = tls
            .export_keying_material([0u8; 32], b"pcsend session", None)
            .map_err(|e| Error::new(Kind::Internal, format!("cannot bind session: {e}")))?;
        let copy = sock.try_clone().map_err(lost)?;
        tls.set_buffer_limit(Some(1 << 20));
        let writer = sock.try_clone().map_err(lost)?;
        let sock = Socket { reader: BufReader::with_capacity(WRITE_BUFFER, sock), writer };
        let stream: Box<dyn Stream> = Box::new(StreamOwned::new(tls, sock));
        Ok(Conn {
            stream: BufReader::with_capacity(WRITE_BUFFER, stream),
            sock: copy,
            out: Vec::new(),
            peer_fingerprint,
            binding,
            sent: 0,
            got: Arc::default(),
        })
    }};
}

fn tune(sock: &TcpStream) -> std::io::Result<()> {
    sock.set_nonblocking(false)?;
    sock.set_nodelay(true)?;
    // Notices an unplugged cable or a PC that went to sleep.
    let alive = socket2::TcpKeepalive::new().with_time(Duration::from_secs(10)).with_interval(Duration::from_secs(3));
    socket2::SockRef::from(sock).set_tcp_keepalive(&alive)
}

impl Conn {
    pub fn connect(addr: SocketAddr, config: Arc<ClientConfig>, timeout: Duration) -> Result<Conn> {
        let sock = TcpStream::connect_timeout(&addr, timeout).map_err(|e| Error::new(Kind::DeviceOffline, format!("{addr}: {e}")))?;
        tune(&sock).map_err(lost)?;
        let name = ServerName::try_from("pcsend").expect("valid name");
        let tls = ClientConnection::new(config, name).map_err(|e| Error::new(Kind::Internal, e.to_string()))?;
        finish_handshake!(tls, sock)
    }

    pub fn accept(sock: TcpStream, config: Arc<ServerConfig>) -> Result<Conn> {
        tune(&sock).map_err(lost)?;
        let tls = ServerConnection::new(config).map_err(|e| Error::new(Kind::Internal, e.to_string()))?;
        let copy = sock.try_clone().map_err(lost)?;
        let result: Result<Conn> = (|| finish_handshake!(tls, sock))();
        if result.is_err() {
            // Otherwise the reason we refused could be lost on its way.
            drain(copy);
        }
        result
    }

    pub fn set_timeout(&self, t: Option<Duration>) -> Result<()> {
        self.sock.set_read_timeout(t).map_err(lost)
    }

    fn frame(&mut self, tag: u8, data: &[u8]) -> Result<()> {
        if data.len() > MAX_FRAME {
            return err(Kind::Rejected, "too many files at once. Send them in parts");
        }
        self.out.push(tag);
        self.out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        self.sent += data.len() as u64;
        if self.out.len() + data.len() < WRITE_BUFFER {
            self.out.extend_from_slice(data);
            return Ok(());
        }
        let out = std::mem::take(&mut self.out);
        let stream = self.stream.get_mut();
        stream.write_all(&out).and_then(|_| stream.write_all(data)).map_err(lost)
    }

    /// Queues a message. Call `flush` before waiting for an answer.
    pub fn queue<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        let data = postcard::to_stdvec(msg).map_err(|e| Error::new(Kind::Internal, e.to_string()))?;
        match (data.len() > PACK_ABOVE).then(|| pack(&data)).flatten() {
            Some(small) => self.frame(2, &small),
            None => self.frame(0, &data),
        }
    }

    /// Sends data that `pack` compressed. It arrives as it was before.
    pub fn packed(&mut self, data: &[u8]) -> Result<()> {
        self.frame(3, data)
    }

    pub fn data(&mut self, data: &[u8]) -> Result<()> {
        self.frame(1, data)
    }

    pub fn flush(&mut self) -> Result<()> {
        let out = std::mem::take(&mut self.out);
        let stream = self.stream.get_mut();
        stream.write_all(&out).and_then(|_| stream.flush()).map_err(lost)
    }

    pub fn send<T: Serialize>(&mut self, msg: &T) -> Result<()> {
        self.queue(msg)?;
        self.flush()
    }

    pub fn frame_in(&mut self) -> Result<Frame> {
        let mut head = [0u8; 5];
        self.stream.read_exact(&mut head).map_err(lost)?;
        let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
        if len > MAX_FRAME {
            return err(Kind::Rejected, "message too large");
        }
        // Grows as data arrives, so a false length cannot reserve memory.
        let mut data = Vec::with_capacity(len.min(4 << 20));
        let got = (&mut self.stream).take(len as u64).read_to_end(&mut data).map_err(lost)?;
        if got != len {
            return err(Kind::Interrupted, "connection lost");
        }
        let frame = match head[0] {
            0 => Frame::Message(data),
            1 => Frame::Data(data),
            2 => Frame::Message(unpack(&data)?),
            3 => Frame::Data(unpack(&data)?),
            _ => return err(Kind::Rejected, "unknown message"),
        };
        if let Frame::Data(d) = &frame {
            self.got.fetch_add(d.len() as u64, Ordering::Relaxed);
        }
        Ok(frame)
    }

    pub fn recv<T: DeserializeOwned>(&mut self) -> Result<T> {
        match self.frame_in()? {
            Frame::Message(data) => decode(&data),
            Frame::Data(_) => err(Kind::Rejected, "unexpected data"),
        }
    }

    /// True if the other side sent something while we were sending.
    pub fn has_incoming(&self) -> bool {
        if !self.stream.buffer().is_empty() {
            return true;
        }
        if self.sock.set_nonblocking(true).is_err() {
            return false;
        }
        let ready = matches!(self.sock.peek(&mut [0u8; 1]), Ok(n) if n > 0);
        let _ = self.sock.set_nonblocking(false);
        ready
    }

    /// Lets an error message arrive before the connection is closed.
    pub fn linger(&mut self) {
        if let Ok(copy) = self.sock.try_clone() {
            drain(copy);
        }
    }
}

/// Compresses data, with its length in front. `None` if that hardly helps.
pub fn pack(data: &[u8]) -> Option<Vec<u8>> {
    let small = zstd::bulk::compress(data, 1).ok()?;
    if small.len() + small.len() / 16 > data.len() {
        return None;
    }
    let mut out = (data.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&small);
    Some(out)
}

pub fn unpack(data: &[u8]) -> Result<Vec<u8>> {
    let bad = || Error::new(Kind::Rejected, "damaged data");
    let (len, data) = data.split_first_chunk::<4>().ok_or_else(bad)?;
    let len = u32::from_le_bytes(*len) as usize;
    if len > MAX_FRAME {
        return Err(bad());
    }
    let out = zstd::bulk::decompress(data, len).map_err(|_| bad())?;
    if out.len() == len { Ok(out) } else { Err(bad()) }
}

/// Closing with unread data makes Windows drop what we sent last.
fn drain(mut sock: TcpStream) {
    let _ = sock.shutdown(std::net::Shutdown::Write);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
    let end = Instant::now() + Duration::from_secs(5);
    let mut buf = [0u8; 65536];
    while Instant::now() < end && matches!(sock.read(&mut buf), Ok(n) if n > 0) {}
}

pub fn decode<T: DeserializeOwned>(data: &[u8]) -> Result<T> {
    postcard::from_bytes(data).map_err(|_| Error::new(Kind::Rejected, "message not understood. Are both PCs on the same version?"))
}

fn is_tailscale(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

/// Only the local network, Tailscale and this PC itself.
pub fn allowed(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local() || v4.is_loopback() || is_tailscale(v4),
        IpAddr::V6(_) => false,
    }
}

pub fn via(ip: IpAddr) -> &'static str {
    match ip {
        IpAddr::V4(v4) if is_tailscale(v4) => "tailscale",
        IpAddr::V4(v4) if v4.is_loopback() => "local",
        _ => "lan",
    }
}

fn is_virtual(name: &str) -> bool {
    let n = name.to_lowercase();
    ["vethernet", "virtualbox", "vmware", "docker", "wsl", "hyper-v", "loopback", "bluetooth"].iter().any(|v| n.contains(v))
}

/// This PC's addresses that another PC could use, LAN first.
pub fn local_addresses() -> Vec<Ipv4Addr> {
    let mut list: Vec<Ipv4Addr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !is_virtual(&i.name))
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if allowed(v4.into()) && !v4.is_loopback() && !v4.is_link_local() => Some(v4),
            _ => None,
        })
        .collect();
    list.sort_by_key(|ip| (is_tailscale(*ip), *ip));
    list.dedup();
    list
}

/// The addresses to show a person: the one this PC uses for its network, and Tailscale's.
pub fn main_addresses() -> Vec<Ipv4Addr> {
    let all = local_addresses();
    // Only asks Windows which way it would go. Nothing is sent.
    let route = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|s| s.connect("192.0.2.1:9").and_then(|_| s.local_addr()));
    let main = route.ok().map(|a| a.ip());
    if !all.iter().any(|ip| Some(IpAddr::V4(*ip)) == main) {
        return all;
    }
    all.into_iter().filter(|ip| Some(IpAddr::V4(*ip)) == main || is_tailscale(*ip)).collect()
}

pub fn no_discovery() -> bool {
    cfg!(test) || std::env::var_os("PCSEND_NO_DISCOVERY").is_some()
}

/// Tests stay inside this PC, so no firewall has a reason to ask about them.
pub fn local_only() -> bool {
    cfg!(test) || std::env::var_os("PCSEND_LOCAL_ONLY").is_some()
}

fn mdns() -> Option<ServiceDaemon> {
    if no_discovery() {
        return None;
    }
    let daemon = ServiceDaemon::new().ok()?;
    let _ = daemon.disable_interface(vec![IfKind::IPv6, IfKind::LoopbackV4]);
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if is_virtual(&i.name) || matches!(i.ip(), IpAddr::V4(v4) if is_tailscale(v4)) {
            let _ = daemon.disable_interface(IfKind::Name(i.name));
        }
    }
    Some(daemon)
}

/// Announces a service until the returned value is dropped.
pub struct Announcement(Option<ServiceDaemon>);

impl Drop for Announcement {
    fn drop(&mut self) {
        if let Some(d) = self.0.take()
            && let Ok(done) = d.shutdown()
        {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
    }
}

pub fn announce(service: &str, id: &str, name: &str, port: u16) -> Announcement {
    let daemon = mdns();
    if let Some(d) = &daemon {
        let ips: Vec<IpAddr> = local_addresses().into_iter().filter(|i| !is_tailscale(*i)).map(IpAddr::V4).collect();
        let short = &id[..16.min(id.len())];
        let host = format!("pcsend-{short}.local.");
        let props = [("id", id), ("name", name)];
        if let Ok(info) = ServiceInfo::new(service, short, &host, &ips[..], port, &props[..]) {
            // Follows address changes, such as after switching networks.
            let _ = d.register(info.enable_addr_auto());
        }
    }
    Announcement(daemon)
}

/// Collects announced addresses. With `id`, stops as soon as that PC answers.
pub fn browse(service: &str, id: Option<&str>, time: Duration) -> Vec<SocketAddr> {
    let Some(daemon) = mdns() else { return vec![] };
    let Ok(events) = daemon.browse(service) else { return vec![] };
    let mut end = Instant::now() + time;
    let mut found = vec![];
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        let Ok(event) = events.recv_timeout(left) else { break };
        let ServiceEvent::ServiceResolved(s) = event else { continue };
        if id.is_some_and(|id| s.txt_properties.get_property_val_str("id") != Some(id)) {
            continue;
        }
        for ip in s.get_addresses_v4() {
            let addr = SocketAddr::new(ip.into(), s.port);
            if allowed(ip.into()) && !found.contains(&addr) {
                found.push(addr);
            }
        }
        // Allows a moment for other addresses or PCs to answer too.
        end = end.min(Instant::now() + Duration::from_millis(400));
    }
    let _ = daemon.shutdown();
    found
}

/// Addresses of other Windows PCs that are online on Tailscale.
pub fn tailscale_peers() -> Vec<Ipv4Addr> {
    if no_discovery() {
        return vec![];
    }
    let run = |exe: &str| crate::service::quiet(exe).args(["status", "--json"]).output().ok();
    let Some(out) = run("tailscale").or_else(|| run(r"C:\Program Files\Tailscale\tailscale.exe")) else {
        return vec![];
    };
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let peers = json["Peer"].as_object().cloned().unwrap_or_default();
    peers
        .values()
        .filter(|p| p["Online"] == true && p["OS"] == "windows")
        .flat_map(|p| p["TailscaleIPs"].as_array().cloned().unwrap_or_default())
        .filter_map(|ip| ip.as_str()?.parse().ok())
        .collect()
}

/// Tries every address at once and returns the connections that succeed.
/// With `first`, returns as soon as one does.
pub fn race(addrs: Vec<SocketAddr>, config: Arc<ClientConfig>, timeout: Duration, first: bool) -> (Vec<(SocketAddr, Conn)>, Option<Error>) {
    let (tx, rx) = mpsc::channel();
    for addr in addrs {
        let (tx, config) = (tx.clone(), config.clone());
        std::thread::spawn(move || {
            let _ = tx.send((addr, Conn::connect(addr, config, timeout)));
        });
    }
    drop(tx);
    let (mut ok, mut problem) = (vec![], None);
    for (addr, result) in rx {
        match result {
            Ok(c) => {
                ok.push((addr, c));
                if first {
                    break;
                }
            }
            Err(e) if e.kind == Kind::NotPaired => problem = Some(e),
            Err(_) => {}
        }
    }
    (ok, problem)
}

pub fn parse_address(text: &str, default_port: u16) -> Result<SocketAddr> {
    let addr = match text.parse::<SocketAddr>() {
        Ok(a) => a,
        Err(_) => match text.parse::<IpAddr>() {
            Ok(ip) => SocketAddr::new(ip, default_port),
            Err(_) => return err(Kind::Usage, format!("{text:?} is not an IP address")),
        },
    };
    if !allowed(addr.ip()) {
        return err(Kind::Rejected, format!("{} is not a local or Tailscale address", addr.ip()));
    }
    Ok(addr)
}

/// Finds a paired PC: saved LAN addresses, then discovery, then Tailscale.
pub fn dial(config: &Config, id: &Identity, peer: &Peer, address: Option<&str>) -> Result<(Conn, &'static str)> {
    let tls = tls::client(id, Trust::Only(vec![peer.fingerprint.clone()]))?;
    // The other PC said which port it uses.
    let port = peer.addresses.iter().find_map(|a| Some(a.parse::<SocketAddr>().ok()?.port())).map_or_else(|| config.port(), Ok)?;
    let mut problem = None;
    let mut attempt = |addrs: Vec<SocketAddr>, ms: u64| {
        let (mut found, p) = race(addrs, tls.clone(), Duration::from_millis(ms), true);
        problem = problem.take().or(p);
        found.pop()
    };
    let hit = if let Some(a) = address {
        attempt(vec![parse_address(a, port)?], 5000)
    } else {
        let saved: Vec<SocketAddr> =
            peer.addresses.iter().filter_map(|a| a.parse().ok()).filter(|a: &SocketAddr| allowed(a.ip())).collect();
        let (tail, lan): (Vec<_>, Vec<_>) = saved.into_iter().partition(|a| via(a.ip()) == "tailscale");
        attempt(lan, 700)
            .or_else(|| attempt(browse(RECEIVE_SERVICE, Some(&peer.id), Duration::from_millis(2000)), 1500))
            .or_else(|| attempt(tail, 2500))
            .or_else(|| attempt(tailscale_peers().into_iter().map(|ip| SocketAddr::new(ip.into(), port)).collect(), 2500))
    };
    match hit {
        Some((addr, conn)) => {
            config.remember_address(&peer.id, &addr.to_string());
            Ok((conn, via(addr.ip())))
        }
        None => match problem {
            Some(p) => Err(p),
            None => {
                err(Kind::DeviceOffline, format!("{} did not answer. Is pcsend open there, and does its firewall allow it?", peer.name))
            }
        },
    }
}

/// Every paired PC, and how it is reached if it is online.
pub fn devices(config: &Config) -> Result<Vec<(Peer, Option<String>)>> {
    let id = config.identity()?;
    let peers = config.peers();
    let online: Vec<Option<String>> = std::thread::scope(|s| {
        let jobs: Vec<_> = peers.iter().map(|p| s.spawn(|| dial(config, &id, p, None).ok().map(|(_, via)| via.to_string()))).collect();
        jobs.into_iter().map(|j| j.join().unwrap_or(None)).collect()
    });
    Ok(peers.into_iter().zip(online).collect())
}

pub fn listen(port: u16) -> Result<std::net::TcpListener> {
    let on = if local_only() { "127.0.0.1" } else { "0.0.0.0" };
    std::net::TcpListener::bind((on, port)).map_err(|e| Error::new(Kind::Setup, format!("cannot listen on port {port}: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_local_addresses_are_allowed() {
        for ip in ["192.168.1.5", "10.0.0.1", "172.16.0.1", "169.254.1.1", "100.100.1.1", "127.0.0.1"] {
            assert!(allowed(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "100.1.1.1", "172.32.0.1", "2001:db8::1"] {
            assert!(!allowed(ip.parse().unwrap()), "{ip}");
        }
    }
}
