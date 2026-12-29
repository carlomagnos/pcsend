//! Serves a page to phones, which pair with the code and send files to the inbox.
//!
//! The page comes over plain HTTP, because a browser would warn about a
//! certificate this PC made itself. `pcsend_phone` encrypts everything after that.

use crate::config::{Config, random_hex};
use crate::error::{Context, Error, Kind, Result, err};
use crate::look::Meter;
use crate::pair::Code;
use crate::text::Text;
use crate::{files, net, paths, send, staging, transfer};
use pcsend_phone::{HEAD, Pending, SESSION, Session, answer};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpStream};
use std::os::windows::fs::FileExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("../phone/page.html");
const SCRIPT: &str = include_str!("../phone/page.js");
const ICON: &[u8] = include_bytes!("../assets/phone.png");
/// Made from `phone/src` with `phone/build.ps1`.
const WASM: &[u8] = include_bytes!("../phone/page.wasm");

/// The same as in `page.js`.
const PIECE: u64 = 2 << 20;
const MAX_CONNECTIONS: usize = 48;
const MAX_PHONES: usize = 16;
const HEADERS: &str = "Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
    Content-Security-Policy: default-src 'none'; script-src 'self' 'wasm-unsafe-eval'; style-src 'unsafe-inline'; connect-src 'self'; \
    img-src 'self' blob:; media-src blob:; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\n";

type Id = [u8; SESSION];
/// Status and message for the page. It asks for a new code after 401.
type Reply = std::result::Result<Vec<u8>, (u16, String)>;

struct Upload {
    name: String,
    path: PathBuf,
    file: Arc<File>,
    /// Where it goes. Settings can change while it arrives.
    inbox: PathBuf,
    modified: u64,
    pieces: HashSet<u64>,
    meter: Meter,
}

/// The finished file has moved away by then, so this only removes what a phone gave up.
impl Drop for Upload {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        staging::tidy(&self.inbox, "phone");
    }
}

/// A file for the phone, which asks for its pieces.
struct Offered {
    id: u32,
    name: String,
    file: Arc<File>,
    pieces: HashSet<u64>,
    meter: Meter,
}

struct Phone {
    name: String,
    session: Session,
    seen: Instant,
    uploads: HashMap<u32, Upload>,
    finished: HashSet<u32>,
    offered: Vec<Offered>,
    /// Texts for the phone: a number, the length of the plain text, and the data.
    texts: Vec<(u32, usize, Arc<Vec<u8>>)>,
    /// Texts that came from it.
    heard: HashSet<u32>,
    /// How many files and texts were offered, and how many files arrived.
    count: u32,
    sent: usize,
}

#[derive(Default)]
struct State {
    code: Option<Arc<Code>>,
    waiting: HashMap<Id, (Pending, Arc<Code>)>,
    phones: HashMap<Id, Phone>,
}

struct Server {
    config: Config,
    name: String,
    port: u16,
    state: Mutex<State>,
    connected: Box<dyn Fn(&str) + Send + Sync>,
}

/// Phones stay connected until this program ends.
pub struct Phones {
    server: Arc<Server>,
    pub link: String,
}

/// What the app shows about a phone.
pub struct View {
    pub name: String,
    /// Phones pause a page when the screen is off.
    pub away: bool,
    /// Files from it, files it got, and files it did not get yet.
    pub arrived: usize,
    pub sent: usize,
    pub waiting: usize,
    /// Texts it did not get yet.
    pub texts: usize,
    /// Name, percent and speed of what is on its way, in either direction.
    pub now: Option<(String, u64, Option<u64>)>,
}

fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("Windows random generator failed");
    b
}

fn no(status: u16, why: impl Into<String>) -> (u16, String) {
    (status, why.into())
}

/// A phone has names that Windows does not allow. They are changed instead of refused.
fn safe_name(name: &str) -> String {
    let bad = |c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c);
    let name: String = name.chars().map(|c| if bad(c) { '_' } else { c }).take(120).collect();
    let name = name.trim().trim_end_matches(['.', ' ']).to_string();
    if paths::check_name(&name).is_ok() { name } else { format!("file {name}").trim().replace("file .", "file ") }
}

fn device(agent: &str) -> &'static str {
    let known = [("iPhone", "iPhone"), ("iPad", "iPad"), ("Android", "Android"), ("Macintosh", "Mac"), ("Windows", "PC browser")];
    known.iter().find(|(part, _)| agent.contains(part)).map_or("Browser", |(_, name)| name)
}

impl Phones {
    /// `connected` is called with the name of each phone that pairs.
    pub fn start(config: &Config, connected: impl Fn(&str) + Send + Sync + 'static) -> Result<Phones> {
        let port = std::env::var("PCSEND_PHONE_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(47812);
        Phones::on(config, port, connected)
    }

    fn on(config: &Config, port: u16, connected: impl Fn(&str) + Send + Sync + 'static) -> Result<Phones> {
        let listener = net::listen(port)?;
        let port = listener.local_addr().context("cannot listen for phones")?.port();
        let ip = if net::local_only() { Ipv4Addr::LOCALHOST } else { *net::main_addresses().first().unwrap_or(&Ipv4Addr::LOCALHOST) };
        let server = Arc::new(Server {
            config: config.clone(),
            name: config.name()?,
            port,
            state: Mutex::default(),
            connected: Box::new(connected),
        });
        // Only one program can have the port, so nobody is using what is left here.
        let inbox = config.inbox()?;
        let _ = std::fs::remove_dir_all(inbox.join(".pcsend").join("phone"));
        staging::tidy(&inbox, "phone");
        let phones = Phones { server: server.clone(), link: format!("{ip}:{port}") };
        std::thread::spawn(move || {
            let open = Arc::new(AtomicUsize::new(0));
            loop {
                let Ok((sock, addr)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                };
                if !net::allowed(addr.ip()) || open.load(Ordering::SeqCst) >= MAX_CONNECTIONS {
                    continue;
                }
                open.fetch_add(1, Ordering::SeqCst);
                let (server, open) = (server.clone(), open.clone());
                std::thread::spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| server.talk(sock)));
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        Ok(phones)
    }

    /// The code that phones can enter now.
    pub fn set_code(&self, code: Option<Arc<Code>>) {
        let mut s = self.server.state.lock().unwrap();
        s.waiting.clear();
        s.code = code;
    }

    /// Lets a phone have these files. It gets them the next time its page asks.
    pub fn offer(&self, phone: &str, files: &[PathBuf]) -> Result<()> {
        let open = |path: &PathBuf| {
            let what = || format!("cannot read {}", path.display());
            let file = File::open(path).context(what())?;
            let m = file.metadata().context(what())?;
            if m.is_dir() {
                return err(Kind::Usage, "phones cannot take folders. Choose the files inside");
            }
            let mut meter = Meter::default();
            meter.add(Instant::now(), 0, m.len());
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            Ok(Offered { id: 0, name, file: file.into(), pieces: HashSet::new(), meter })
        };
        let files = files.iter().map(open).collect::<Result<Vec<_>>>()?;
        let mut s = self.server.state.lock().unwrap();
        let Some(p) = s.phones.values_mut().find(|p| p.name == phone) else {
            return err(Kind::DeviceOffline, format!("{phone} is no longer connected"));
        };
        for mut f in files {
            p.count += 1;
            f.id = p.count;
            p.offered.push(f);
        }
        Ok(())
    }

    /// Lets a phone have this text. It gets it the next time its page asks.
    pub fn offer_text(&self, phone: &str, text: Text) -> Result<()> {
        let mut s = self.server.state.lock().unwrap();
        let Some(p) = s.phones.values_mut().find(|p| p.name == phone) else {
            return err(Kind::DeviceOffline, format!("{phone} is no longer connected"));
        };
        p.count += 1;
        let data = [text.plain.as_bytes(), text.html.as_deref().unwrap_or("").as_bytes()].concat();
        p.texts.push((p.count, text.plain.len(), data.into()));
        Ok(())
    }

    pub fn disconnect(&self, phone: &str) {
        self.server.state.lock().unwrap().phones.retain(|_, p| p.name != phone);
    }

    pub fn list(&self) -> Vec<View> {
        let s = self.server.state.lock().unwrap();
        let view = |p: &Phone| {
            let from = p.uploads.values().next().map(|u| (&u.name, &u.meter));
            let to = p.offered.iter().find(|o| !o.pieces.is_empty()).map(|o| (&o.name, &o.meter));
            View {
                name: p.name.clone(),
                away: p.seen.elapsed() > Duration::from_secs(8),
                arrived: p.finished.len(),
                sent: p.sent,
                waiting: p.offered.len(),
                texts: p.texts.len(),
                now: from.or(to).map(|(name, m)| (name.clone(), m.percent(), m.speed())),
            }
        };
        let mut all: Vec<View> = s.phones.values().map(view).collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    }
}

/// Closing pcsend disconnects every phone, and removes what did not arrive completely.
impl Drop for Phones {
    fn drop(&mut self) {
        if let Ok(mut s) = self.server.state.lock() {
            s.phones.clear();
        }
    }
}

impl Server {
    fn pair(&self, hello: &[u8]) -> Reply {
        // Another PC's attempt can hold the code for seconds, so never wait for it with the state locked.
        let code = self.state.lock().unwrap().code.clone();
        let code = code.filter(|c| c.works()).ok_or_else(|| no(403, "Press p in pcsend on the PC to get a code"))?;
        let mut s = self.state.lock().unwrap();
        if s.waiting.len() >= 64 {
            s.waiting.clear();
        }
        let (pending, mine) = answer(&code.digits, &random(), hello).ok_or_else(|| no(400, "Pairing failed. Try again"))?;
        let id: Id = random();
        s.waiting.insert(id, (pending, code));
        Ok([&id[..], &mine].concat())
    }

    fn proof(&self, body: &[u8], agent: &str) -> Reply {
        let old = || no(403, "That code has expired. Enter the new one");
        let (id, proof) = body.split_first_chunk::<SESSION>().ok_or_else(old)?;
        let proof: &[u8; 32] = proof.try_into().map_err(|_| old())?;
        let (name, mine) = {
            let (pending, code) = self.state.lock().unwrap().waiting.remove(id).ok_or_else(old)?;
            let checked = code.attempt(|| pending.check(proof)).ok_or_else(old)?;
            let (session, mine) = checked.ok_or_else(|| no(403, "That code is not right. Check it on the PC"))?;
            let mut s = self.state.lock().unwrap();
            if s.phones.len() >= MAX_PHONES {
                // Forgets the one that has been quiet for the longest time.
                let oldest = s.phones.iter().min_by_key(|(_, p)| p.seen).map(|(id, _)| *id);
                oldest.and_then(|id| s.phones.remove(&id));
            }
            let kind = device(agent);
            let taken = |n: &str| s.phones.values().any(|p| p.name == n);
            let name = (1..).map(|i| if i == 1 { kind.into() } else { format!("{kind} {i}") }).find(|n| !taken(n)).expect("endless");
            let phone = Phone {
                name: name.clone(),
                session,
                seen: Instant::now(),
                uploads: HashMap::new(),
                finished: HashSet::new(),
                offered: vec![],
                texts: vec![],
                heard: HashSet::new(),
                count: 0,
                sent: 0,
            };
            s.phones.insert(*id, phone);
            (name, mine)
        };
        (self.connected)(&name);
        Ok(mine.to_vec())
    }

    fn message(&self, mut body: Vec<u8>) -> Reply {
        let gone = || no(401, "Not connected to the PC any more. Enter its new code");
        let id = *body.first_chunk::<SESSION>().ok_or_else(gone)?;
        let (counter, length) = {
            let mut s = self.state.lock().unwrap();
            let phone = s.phones.get_mut(&id).ok_or_else(gone)?;
            let (counter, content) = phone.session.open(&mut body).ok_or_else(gone)?;
            phone.seen = Instant::now();
            (counter, content.len())
        };
        let reply = self.act(&id, &body[HEAD..HEAD + length])?;
        let s = self.state.lock().unwrap();
        Ok(s.phones.get(&id).ok_or_else(gone)?.session.reply(counter, reply))
    }

    /// Does what a genuine message says. Doing the same twice is harmless, since answers get lost.
    fn act(&self, id: &Id, content: &[u8]) -> Reply {
        let bad = || no(400, "The PC did not understand this. Load the page again");
        let failed = |e: Error| match e.kind {
            Kind::DiskFull => no(507, "The PC's disk is full"),
            _ => no(500, format!("The PC cannot save this: {}", e.message)),
        };
        let (kind, rest) = content.split_first().ok_or_else(bad)?;
        // The page is there, and asks which files it can get.
        if *kind == 0 {
            let s = self.state.lock().unwrap();
            let Some(p) = s.phones.get(id) else { return Err(bad()) };
            let files = p.offered.iter().map(|o| serde_json::json!({"id": o.id, "name": o.name, "size": o.meter.total}));
            let texts = p.texts.iter().map(|(id, plain, data)| serde_json::json!({"id": id, "text": plain, "size": data.len()}));
            let list: Vec<_> = files.chain(texts).collect();
            return Ok(serde_json::Value::from(list).to_string().into_bytes());
        }
        let (number, rest) = rest.split_first_chunk().ok_or_else(bad)?;
        let (value, data) = rest.split_first_chunk().ok_or_else(bad)?;
        let (number, value) = (u32::from_le_bytes(*number), u64::from_le_bytes(*value));
        let mut s = self.state.lock().unwrap();
        let phone = s.phones.get_mut(id).ok_or_else(bad)?;
        if *kind <= 3 && phone.finished.contains(&number) {
            return Ok(vec![]);
        }
        match kind {
            // A new file: its size, when it was changed, and its name.
            1 if phone.uploads.contains_key(&number) => Ok(vec![]),
            1 => {
                let (modified, name) = data.split_first_chunk().ok_or_else(bad)?;
                // The page sends one at a time, so others were given up.
                phone.uploads.clear();
                let inbox = self.config.inbox().map_err(failed)?;
                let folder = staging::create(&inbox, "phone").map_err(failed)?;
                if transfer::free_space(&folder).is_some_and(|free| free < value.saturating_add(64 << 20)) {
                    staging::tidy(&inbox, "phone");
                    return Err(no(507, "The PC does not have enough space for this"));
                }
                let path = folder.join(random_hex(16));
                let file = File::create_new(&path).context("cannot create a file").map_err(failed)?;
                let mut meter = Meter::default();
                meter.add(Instant::now(), 0, value);
                let (name, modified) = (safe_name(&String::from_utf8_lossy(name)), u64::from_le_bytes(*modified));
                phone.uploads.insert(number, Upload { name, path, file: file.into(), inbox, modified, pieces: HashSet::new(), meter });
                Ok(vec![])
            }
            // A piece, and where it belongs.
            2 => {
                let u = phone.uploads.get(&number).ok_or_else(bad)?;
                let size = u.meter.total;
                if value % PIECE != 0 || value >= size || data.len() as u64 != PIECE.min(size - value) {
                    return Err(bad());
                }
                let file = u.file.clone();
                drop(s);
                let mut done = 0;
                while done < data.len() {
                    let n = file.seek_write(&data[done..], value + done as u64).context("cannot write").map_err(failed)?;
                    done += n;
                }
                let mut s = self.state.lock().unwrap();
                if let Some(u) = s.phones.get_mut(id).and_then(|p| p.uploads.get_mut(&number))
                    && u.pieces.insert(value)
                {
                    let done = u.meter.done + data.len() as u64;
                    u.meter.add(Instant::now(), done, size);
                }
                Ok(vec![])
            }
            3 => {
                let u = phone.uploads.get(&number).ok_or_else(bad)?;
                if u.meter.done != u.meter.total {
                    return Err(bad());
                }
                files::set_time(&u.path, ((u.modified / 1000) as i64, (u.modified % 1000) as u32 * 1_000_000));
                send::place(&self.config, &u.inbox, &u.path, &u.name, false).map_err(failed)?;
                phone.uploads.remove(&number);
                phone.finished.insert(number);
                Ok(vec![])
            }
            // A piece of an offered file.
            4 => {
                let changed = || no(410, "This file was changed or removed on the PC");
                let o = phone.offered.iter().find(|o| o.id == number).ok_or_else(changed)?;
                let (file, size) = (o.file.clone(), o.meter.total);
                if value % PIECE != 0 || value >= size {
                    return Err(bad());
                }
                drop(s);
                let mut piece = vec![0; PIECE.min(size - value) as usize];
                let mut done = 0;
                while done < piece.len() {
                    match file.seek_read(&mut piece[done..], value + done as u64) {
                        Ok(n) if n > 0 => done += n,
                        _ => return Err(changed()),
                    }
                }
                let mut s = self.state.lock().unwrap();
                if let Some(o) = s.phones.get_mut(id).and_then(|p| p.offered.iter_mut().find(|o| o.id == number))
                    && o.pieces.insert(value)
                {
                    let done = o.meter.done + piece.len() as u64;
                    o.meter.add(Instant::now(), done, size);
                }
                Ok(piece)
            }
            // The phone has all of it, or gave up.
            5 => {
                let before = phone.offered.len();
                phone.offered.retain(|o| o.id != number);
                phone.texts.retain(|t| t.0 != number);
                if value == 1 && phone.offered.len() < before {
                    phone.sent += 1;
                }
                Ok(vec![])
            }
            // Text: the length of the plain part, then that part, then the same with its formatting.
            6 => {
                if phone.heard.contains(&number) {
                    return Ok(vec![]);
                }
                let at = usize::try_from(value).ok().filter(|v| *v <= data.len()).ok_or_else(bad)?;
                let part = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| bad());
                let (plain, html) = (part(&data[..at])?, part(&data[at..])?);
                let text = Text::new(plain, Some(html).filter(|h| !h.is_empty()));
                text.check().map_err(|e| no(400, e.message))?;
                self.config.add_text(&phone.name, text);
                phone.heard.insert(number);
                Ok(vec![])
            }
            // A text for the phone, all at once.
            7 => {
                let t = phone.texts.iter().find(|t| t.0 == number).ok_or_else(|| no(410, "This text is no longer there"))?;
                Ok(t.2.to_vec())
            }
            _ => Err(bad()),
        }
    }

    /// A small HTTP server: only what the page needs.
    fn talk(&self, sock: TcpStream) -> std::io::Result<()> {
        sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        sock.set_write_timeout(Some(Duration::from_secs(60)))?;
        sock.set_nodelay(true)?;
        let mut out = sock.try_clone()?;
        let mut input = BufReader::with_capacity(1 << 16, sock);
        loop {
            let (mut lines, mut left) = (vec![], 16_384);
            loop {
                let mut line = String::new();
                let n = input.by_ref().take(left).read_line(&mut line)?;
                if !line.ends_with('\n') {
                    return Ok(());
                }
                left -= n as u64;
                if line.trim().is_empty() {
                    break;
                }
                lines.push(line.trim().to_string());
            }
            let header = |name: &str| {
                let named = |l: &String| l.split_once(':').filter(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string());
                lines.iter().skip(1).find_map(named)
            };
            let host = header("host").unwrap_or_default();
            // Other websites cannot use a phone's browser to reach this.
            let ours = host
                .strip_suffix(&format!(":{}", self.port))
                .is_some_and(|h| h.parse::<Ipv4Addr>().is_ok_and(|ip| net::allowed(IpAddr::V4(ip))));
            let same_site = header("origin").is_none_or(|o| o == format!("http://{host}"));
            let length = header("content-length").map_or(Some(0), |l| l.parse::<usize>().ok());
            let Some(length) = length.filter(|n| *n <= PIECE as usize + 4096) else { return Ok(()) };
            if header("transfer-encoding").is_some() {
                return Ok(());
            }
            let mut body = vec![0; length];
            input.read_exact(&mut body)?;
            let first = lines.first().cloned().unwrap_or_default();
            let mut words = first.split(' ');
            let mut kind = "application/octet-stream";
            let reply = match (words.next().unwrap_or(""), words.next().unwrap_or("")) {
                _ if !ours || !same_site => Err(no(403, "Not allowed")),
                ("GET", "/") => {
                    kind = "text/html; charset=utf-8";
                    Ok(PAGE.replace("{{name}}", &self.name).into_bytes())
                }
                ("GET", "/page.js") => {
                    kind = "text/javascript; charset=utf-8";
                    Ok(SCRIPT.into())
                }
                ("GET", "/page.wasm") => Ok(WASM.into()),
                ("GET", "/icon.png") => {
                    kind = "image/png";
                    Ok(ICON.into())
                }
                ("POST", "/pair") => self.pair(&body),
                ("POST", "/proof") => self.proof(&body, &header("user-agent").unwrap_or_default()),
                ("POST", "/message") => self.message(body),
                _ => Err(no(404, "Not found")),
            };
            let (status, data) = match reply {
                Ok(data) => (200, data),
                Err((status, why)) => {
                    kind = "text/plain; charset=utf-8";
                    (status, why.into_bytes())
                }
            };
            let head = format!("HTTP/1.1 {status} -\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n{HEADERS}\r\n", data.len());
            out.write_all(&[head.as_bytes(), &data].concat())?;
        }
    }
}

/// The link and the pairing code as a QR code. Each character is two dots, one above the other.
/// Browsers never send what is after `#`, so the code stays on the phone, and the page enters it.
pub fn qr(link: &str, digits: &str) -> Vec<String> {
    // Capital letters take less room, which keeps it small enough for a normal window.
    let url = format!("HTTP://{link}/#{digits}");
    let Ok(code) = qrcode::QrCode::with_error_correction_level(url, qrcode::EcLevel::L) else { return vec![] };
    let (w, dots) = (code.width() as i32, code.to_colors());
    let dark = |x: i32, y: i32| (0..w).contains(&x) && (0..w).contains(&y) && dots[(y * w + x) as usize] == qrcode::Color::Dark;
    let dot = |x, y| match (dark(x, y), dark(x, y + 1)) {
        (true, true) => '█',
        (true, false) => '▀',
        (false, true) => '▄',
        _ => ' ',
    };
    (-2..w + 2).step_by(2).map(|y| (-2..w + 2).map(|x| dot(x, y)).collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcsend_phone::{COUNTER, TAG};

    struct Browser {
        port: u16,
        phone: Option<pcsend_phone::Phone>,
        id: Id,
    }

    fn post(port: u16, path: &str, extra: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUser-Agent: Mozilla (iPhone)\r\n{extra}Content-Length: {}\r\n\r\n",
            body.len()
        );
        sock.write_all(&[head.as_bytes(), body].concat()).unwrap();
        let mut input = BufReader::new(sock);
        let (mut status, mut length) = (0, 0);
        loop {
            let mut line = String::new();
            input.read_line(&mut line).unwrap();
            if let Some(s) = line.strip_prefix("HTTP/1.1 ") {
                status = s[..3].parse().unwrap();
            }
            if let Some(n) = line.strip_prefix("Content-Length: ") {
                length = n.trim().parse().unwrap();
            }
            if line.trim().is_empty() {
                break;
            }
        }
        let mut body = vec![0; length];
        input.read_exact(&mut body).unwrap();
        (status, body)
    }

    impl Browser {
        fn pair(port: u16, code: &str) -> (Browser, u16) {
            let (mut phone, hello) = pcsend_phone::Phone::start(code, &random());
            let (status, reply) = post(port, "/pair", "", &hello);
            if status != 200 {
                return (Browser { port, phone: None, id: [0; SESSION] }, status);
            }
            let (id, theirs) = reply.split_first_chunk().unwrap();
            let proof = phone.finish(theirs).unwrap();
            let (status, mine) = post(port, "/proof", "", &[&id[..], &proof].concat());
            assert!(status != 200 || phone.check(&mine.try_into().unwrap()));
            (Browser { port, phone: Some(phone), id: *id }, status)
        }

        fn request(&mut self, content: &[u8]) -> Vec<u8> {
            let mut r = [&self.id[..], &[0; COUNTER], content, &[0; TAG]].concat();
            self.phone.as_mut().unwrap().seal(&mut r).unwrap();
            r
        }

        fn say(&mut self, kind: u8, number: u32, value: u64, data: &[u8]) -> u16 {
            self.ask(kind, number, value, data).0
        }

        fn ask(&mut self, kind: u8, number: u32, value: u64, data: &[u8]) -> (u16, Vec<u8>) {
            let r = self.request(&[&[kind][..], &number.to_le_bytes(), &value.to_le_bytes(), data].concat());
            let counter = u32::from_le_bytes(r[SESSION..HEAD].try_into().unwrap());
            let (status, mut reply) = post(self.port, "/message", "", &r);
            if status == 200 {
                reply = self.phone.as_ref().unwrap().open(counter, &mut reply).unwrap().to_vec();
            }
            (status, reply)
        }

        fn send(&mut self, number: u32, name: &str, data: &[u8]) {
            assert_eq!(self.say(1, number, data.len() as u64, &[&1_600_000_000_000u64.to_le_bytes()[..], name.as_bytes()].concat()), 200);
            for (i, piece) in data.chunks(PIECE as usize).enumerate().rev() {
                assert_eq!(self.say(2, number, i as u64 * PIECE, piece), 200);
            }
            assert_eq!(self.say(3, number, 0, b""), 200);
        }
    }

    fn start() -> (tempfile::TempDir, Phones, u16, PathBuf, Arc<Code>) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().into());
        let inbox = dir.path().join("inbox");
        let settings = crate::config::Settings { inbox: Some(inbox.clone()), ..Default::default() };
        config.save_settings(&settings).unwrap();
        // Any free port.
        let phones = Phones::on(&config, 0, |_| {}).unwrap();
        let code = Arc::new(Code::new());
        phones.set_code(Some(code.clone()));
        let port = phones.server.port;
        (dir, phones, port, inbox, code)
    }

    #[test]
    fn a_phone_sends_files_to_the_inbox() {
        let (_dir, phones, port, inbox, code) = start();
        let (mut b, status) = Browser::pair(port, &code.digits);
        assert_eq!((status, phones.list()[0].name.as_str()), (200, "iPhone"));
        let large: Vec<u8> = (0..PIECE as usize * 2 + 5).map(|i| (i * 7 / 3) as u8).collect();
        b.send(1, "IMG_1.mov", &large);
        b.send(2, "IMG_1.mov", b"another");
        b.send(3, "../../a:b?.txt", b"");
        assert_eq!(std::fs::read(inbox.join("IMG_1.mov")).unwrap(), large);
        assert_eq!(std::fs::read(inbox.join("IMG_1 (2).mov")).unwrap(), b"another");
        assert!(inbox.join(".._.._a_b_.txt").exists());
        let time = std::fs::metadata(inbox.join("IMG_1.mov")).unwrap().modified().unwrap();
        assert_eq!(time.duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(), 1_600_000_000);
        // Finishing twice, because an answer was lost, does not save it twice.
        assert_eq!(b.say(3, 1, 0, b""), 200);
        assert_eq!(phones.list()[0].arrived, 3);
        // Only what arrived is listed, the newest first.
        std::fs::write(inbox.join("mine.txt"), "").unwrap();
        let names: Vec<String> = send::arrived(&phones.server.config, &inbox).into_iter().map(|a| a.0).collect();
        assert_eq!(names, [".._.._a_b_.txt", "IMG_1 (2).mov", "IMG_1.mov"]);
        assert!(!inbox.join("IMG_1 (3).mov").exists());
        assert!(!inbox.join(".pcsend").exists(), "nothing is unfinished");
    }

    #[test]
    fn a_phone_gets_only_what_was_chosen_for_it() {
        let (dir, phones, port, _, code) = start();
        let (mut b, _) = Browser::pair(port, &code.digits);
        assert_eq!(b.ask(0, 0, 0, b"").1, b"[]");
        let large: Vec<u8> = (0..PIECE as usize + 9).map(|i| (i * 5 / 3) as u8).collect();
        let (a, empty) = (dir.path().join("año \"1\".mov".replace('"', "'")), dir.path().join("empty"));
        std::fs::write(&a, &large).unwrap();
        std::fs::write(&empty, "").unwrap();
        assert!(phones.offer("iPhone", &[a.clone(), dir.path().into()]).is_err(), "folders");
        assert!(phones.offer("iPad", std::slice::from_ref(&a)).is_err(), "not connected");
        phones.offer("iPhone", &[a, empty]).unwrap();
        let list: serde_json::Value = serde_json::from_slice(&b.ask(0, 0, 0, b"").1).unwrap();
        assert_eq!(list, serde_json::json!([{"id": 1, "name": "año '1'.mov", "size": large.len()}, {"id": 2, "name": "empty", "size": 0}]));
        let got = [b.ask(4, 1, 0, b"").1, b.ask(4, 1, PIECE, b"").1].concat();
        assert!(got == large);
        assert_eq!(phones.list()[0].now.as_ref().unwrap().1, 100);
        assert_eq!(b.say(4, 1, 1, b""), 400);
        assert_eq!(b.say(4, 1, PIECE * 2, b""), 400);
        assert_eq!(b.say(4, 3, 0, b""), 410);
        assert_eq!((b.say(5, 1, 1, b""), b.say(5, 1, 1, b""), b.say(5, 2, 0, b"")), (200, 200, 200));
        let v = &phones.list()[0];
        assert_eq!((v.sent, v.waiting), (1, 0));
        phones.disconnect("iPhone");
        assert_eq!(b.say(0, 0, 0, b""), 401);
    }

    #[test]
    fn text_goes_both_ways_with_its_formatting() {
        let (_dir, phones, port, _, code) = start();
        let (mut b, _) = Browser::pair(port, &code.digits);
        let (plain, html) = ("• año 😀\n  • two", "<ul><li><b>año</b></li></ul>");
        let both = [plain.as_bytes(), html.as_bytes()].concat();
        // The answer got lost, so it comes twice.
        (0..2).for_each(|_| assert_eq!(b.say(6, 1, plain.len() as u64, &both), 200));
        assert_eq!(b.say(6, 2, 5, b"hello"), 200);
        let texts = phones.server.config.texts();
        assert_eq!(texts.iter().map(|t| t.text.plain.as_str()).collect::<Vec<_>>(), ["hello", plain]);
        assert_eq!((texts[0].text.html.as_deref(), texts[1].text.html.as_deref(), texts[1].from.as_str()), (None, Some(html), "iPhone"));
        // Lengths that make no sense, a character cut in half, and nothing at all.
        for (value, data) in [(9, &b"short"[..]), (u64::MAX, b"x"), (1, "ñ".as_bytes()), (0, b"")] {
            assert_eq!(b.say(6, 3, value, data), 400);
        }
        assert_eq!(phones.list()[0].arrived, 0, "texts are not files");

        assert!(phones.offer_text("iPad", Text::default()).is_err());
        phones.offer_text("iPhone", texts[1].text.clone()).unwrap();
        let list: serde_json::Value = serde_json::from_slice(&b.ask(0, 0, 0, b"").1).unwrap();
        assert_eq!(list, serde_json::json!([{"id": 1, "text": plain.len(), "size": both.len()}]));
        assert_eq!(b.ask(7, 1, 0, b"").1, both);
        assert_eq!((b.say(5, 1, 1, b""), phones.list()[0].texts, b.say(7, 1, 0, b"")), (200, 0, 410));
    }

    #[test]
    fn codes_work_once_and_allow_three_tries() {
        let (_dir, phones, port, _, code) = start();
        assert_eq!(Browser::pair(port, &code.digits).1, 200);
        assert_eq!(Browser::pair(port, &code.digits).1, 403, "used");
        let code = Arc::new(Code::new());
        phones.set_code(Some(code.clone()));
        let wrong = if code.digits == "000000" { "111111" } else { "000000" };
        (0..3).for_each(|_| assert_eq!(Browser::pair(port, wrong).1, 403));
        assert_eq!(Browser::pair(port, &code.digits).1, 403, "too many tries");
        phones.set_code(None);
        assert_eq!(Browser::pair(port, &code.digits).1, 403, "no code");
        assert_eq!(phones.list().len(), 1);
    }

    #[test]
    fn strange_requests_change_nothing() {
        let (_dir, phones, port, inbox, code) = start();
        let (mut b, _) = Browser::pair(port, &code.digits);
        let begin = |b: &mut Browser, size: u64| b.say(1, 1, size, &[&[0; 8][..], b"x.txt"].concat());
        assert_eq!(begin(&mut b, u64::MAX), 507);
        assert_eq!(begin(&mut b, 5), 200);
        assert_eq!(b.say(2, 1, 1, b"abcd"), 400, "not where a piece starts");
        assert_eq!(b.say(2, 1, 0, b"abc"), 400, "too short");
        assert_eq!(b.say(2, 1, PIECE, b"abcde"), 400, "after the end");
        assert_eq!(b.say(2, 9, 0, b"abcde"), 400, "unknown file");
        assert_eq!(b.say(3, 1, 0, b""), 400, "not complete");
        assert_eq!(b.say(9, 1, 0, b""), 400);
        assert!(inbox.join(".pcsend").exists());
        // Replayed and changed messages.
        let r = b.request(&[0]);
        assert_eq!(post(port, "/message", "", &r).0, 200);
        assert_eq!(post(port, "/message", "", &r).0, 401);
        assert_eq!(post(port, "/message", "", &[1; 200]).0, 401);
        assert_eq!(post(port, "/message", "", b"").0, 401);
        // Another website.
        assert_eq!(post(port, "/pair", "Origin: http://example.com\r\n", b"x").0, 403);
        assert!(!inbox.join("x.txt").exists());
        // A phone that leaves takes its unfinished file along.
        phones.disconnect("iPhone");
        assert!(!inbox.join(".pcsend").exists());
    }

    #[test]
    fn names_are_made_safe() {
        for (name, safe) in [
            ("a.txt", "a.txt"),
            ("a/b\\c.txt", "a_b_c.txt"),
            ("  x. ", "x"),
            ("", "file"),
            ("CON.txt", "file CON.txt"),
            (".pcsend", "file pcsend"),
        ] {
            assert_eq!(safe_name(name), safe);
            assert!(paths::check_name(&safe_name(name)).is_ok(), "{name}");
        }
        assert!(paths::check_name(&safe_name(&"😀".repeat(300))).is_ok());
    }

    #[test]
    fn the_qr_code_is_square() {
        let q = qr("192.168.100.100:47812", "482913");
        assert!(q.len() == 15 && q.iter().all(|l| l.chars().count() == 29), "{} x {}", q[0].chars().count(), q.len());
    }
}
