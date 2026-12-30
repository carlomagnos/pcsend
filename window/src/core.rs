//! What the window shows, and what happens when something is chosen in it.
//!
//! Slow work runs on other threads. When something changed, the window is woken and asks for a `View`.

use pcsend::config::{Config, Peer, Settings};
use pcsend::door::Door;
use pcsend::error::{Error, Kind, Result};
use pcsend::look::{self, Meter};
use pcsend::{login, menu, net, old, pair, phone, send, service};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime};

const CHECK: Duration = Duration::from_secs(20);
const SAID: Duration = Duration::from_secs(8);

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Moving {
    /// From 0 to 1.
    pub part: f32,
    /// Only what this PC sends to another PC can be stopped here.
    pub can_stop: bool,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub phone: bool,
    pub state: String,
    pub online: bool,
    pub moving: Option<Moving>,
    pub retry: bool,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Pairing {
    pub code: Option<String>,
    pub left: u64,
    pub link: Option<String>,
    /// Each character is two dots, one above the other.
    pub qr: Vec<String>,
    pub busy: bool,
    pub problem: Option<String>,
    /// Goes up when a code did not work, so what was typed is cleared.
    pub tries: u32,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Setup {
    pub inbox: PathBuf,
    /// Not known at first, because asking Windows takes a while.
    pub firewall: Option<bool>,
    pub receive: bool,
    /// Closing or minimizing the window keeps pcsend open next to the clock.
    pub tray: bool,
    /// Windows starts pcsend.
    pub login: bool,
    pub menu: bool,
    /// An older version still starts at login.
    pub old_login: bool,
    pub shortcut: bool,
    pub warnings: Vec<String>,
    pub busy: bool,
}

#[derive(Clone, Default, PartialEq, Debug)]
pub struct View {
    pub devices: Vec<Device>,
    /// Files that wait for a device.
    pub pending: Option<String>,
    pub pairing: Option<Pairing>,
    pub setup: Setup,
    /// With true, something went wrong.
    pub notice: Option<(String, bool)>,
}

/// What the window has to do itself.
pub enum Event {
    Changed,
    Show,
    /// Something to say when the window is not in front, and the item it is about.
    Tell(String, Option<PathBuf>),
}

struct Sending {
    meter: Meter,
    stop: Arc<AtomicBool>,
}

struct Note {
    text: String,
    at: Instant,
    /// Could not be sent, and can be tried again.
    failed: Vec<PathBuf>,
}

#[derive(Default)]
struct State {
    online: HashMap<String, Option<&'static str>>,
    checked: Option<Instant>,
    sending: HashMap<String, Sending>,
    coming: HashMap<String, Meter>,
    notes: HashMap<String, Note>,
    phones: Option<phone::Phones>,
    pending: Vec<PathBuf>,
    pairing: Option<Pairing>,
    /// Counts codes, so an old one does not change what is shown.
    job: u64,
    setup: Setup,
    notice: Option<(String, bool, Instant)>,
    known: Option<(PathBuf, Vec<(String, SystemTime)>)>,
}

pub struct Core {
    pub config: Config,
    state: Mutex<State>,
    tell: Box<dyn Fn(Event) + Send + Sync>,
    door: OnceLock<Door>,
    _receiver: Option<service::Receiver>,
    /// No code is shown while nobody can see it.
    pub visible: AtomicBool,
}

fn moving(what: &str, m: &Meter) -> String {
    let speed = m.speed().map(|s| format!(", {}/s", look::size(s))).unwrap_or_default();
    let left = m.left().map(|l| format!(", {}", look::time_left(l))).unwrap_or_default();
    format!("{what}{speed}{left}")
}

fn part(m: &Meter) -> f32 {
    if m.total == 0 { 0.0 } else { (m.done as f64 / m.total as f64).min(1.0) as f32 }
}

fn capital(text: &str) -> String {
    let mut c = text.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

impl Core {
    pub fn start(config: Config, shortcut: bool, tell: impl Fn(Event) + Send + Sync + 'static) -> Result<Arc<Core>> {
        let receiver = service::Receiver::start(&config);
        let deaf = receiver.as_ref().err().map(|e| (format!("Other PCs cannot send here: {e}"), true, Instant::now()));
        let inbox = config.inbox()?;
        let settings = config.settings()?;
        let (receive, tray) = (!settings.send_only, settings.tray);
        config.set_send_only(!receive);
        let state = State { notice: deaf, setup: Setup { shortcut, inbox, receive, tray, ..Setup::default() }, ..State::default() };
        let core = Arc::new(Core {
            config,
            state: Mutex::new(state),
            tell: Box::new(tell),
            door: OnceLock::new(),
            _receiver: receiver.ok(),
            visible: AtomicBool::new(false),
        });
        let me = Arc::downgrade(&core);
        let on_files = move |files: Vec<PathBuf>| {
            let me = me.upgrade().ok_or_else(|| Error::new(Kind::Interrupted, "pcsend is closing"))?;
            me.hold(files);
            (me.tell)(Event::Show);
            Ok(())
        };
        let _ = core.door.set(Door::open(&core.config, Arc::new(on_files))?);
        core.spawn(|c| {
            old::clean(&c.config);
            // An entry from an older version gets what is new in this one.
            if menu::is_on() {
                let _ = menu::add();
            }
            c.look_at_setup();
            c.allow();
        });
        core.spawn(|c| {
            let (mut second, mut shown) = (Instant::now(), None::<View>);
            loop {
                if second <= Instant::now() {
                    second = Instant::now() + Duration::from_secs(1);
                    c.every_second();
                }
                let mut view = c.view();
                // A device was paired with a command, or files came in while a device is there to choose.
                let before = shown.as_ref().map_or(&[][..], |v| &v.devices);
                let new = view.devices.iter().find(|d| !before.iter().any(|b| b.id == d.id));
                if view.pairing.is_some() && (new.is_some() || (view.pending.is_some() && !view.devices.is_empty())) {
                    c.stop_pairing();
                    if let Some(d) = new {
                        c.say(format!("{} connected. You can send both ways", d.name), false);
                    }
                    view = c.view();
                }
                // Without a device there is only one thing to do.
                if view.devices.is_empty() && view.pairing.is_none() && c.visible.load(Ordering::SeqCst) {
                    c.pair();
                    view = c.view();
                }
                let busy = view.devices.iter().any(|d| d.moving.is_some()) || view.pairing.is_some();
                if shown.as_ref() != Some(&view) {
                    shown = Some(view);
                    (c.tell)(Event::Changed);
                }
                std::thread::sleep(Duration::from_millis(if busy { 60 } else { 150 }));
            }
        });
        Ok(core)
    }

    fn spawn(self: &Arc<Self>, work: impl FnOnce(&Arc<Core>) + Send + 'static) {
        let me = self.clone();
        std::thread::spawn(move || work(&me));
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn say(&self, text: impl Into<String>, bad: bool) {
        self.state().notice = Some((text.into(), bad, Instant::now()));
    }

    // ---- What is shown
    fn devices(&self, s: &mut State) -> Vec<Device> {
        let coming = self.config.coming();
        s.coming.retain(|id, _| coming.iter().any(|c| c.from == *id));
        for c in &coming {
            s.coming.entry(c.from.clone()).or_default().add(Instant::now(), c.got.load(Ordering::Relaxed).min(c.total), c.total);
        }
        s.notes.retain(|_, n| !n.failed.is_empty() || n.at.elapsed() < SAID);
        let pc = |p: Peer| {
            let reached = s.online.get(&p.id).copied();
            let (sending, coming, note) = (s.sending.get(&p.id), s.coming.get(&p.id), s.notes.get(&p.id));
            let state = match (sending, coming, note, reached) {
                (Some(x), ..) if x.stop.load(Ordering::SeqCst) => "Stopping".into(),
                (Some(x), ..) => moving("Sending", &x.meter),
                (_, Some(m), ..) => moving("Receiving", m),
                (_, _, Some(n), _) => n.text.clone(),
                (.., Some(Some(via))) => format!("Connected, {}", look::network(via)),
                (.., Some(None)) => "Offline. It may be asleep".into(),
                (.., None) => "Connected".into(),
            };
            let sent = sending.map(|x| Moving { part: part(&x.meter), can_stop: !x.stop.load(Ordering::SeqCst) });
            Device {
                moving: sent.or(coming.map(|m| Moving { part: part(m), can_stop: false })),
                retry: sending.is_none() && coming.is_none() && note.is_some_and(|n| !n.failed.is_empty()),
                online: reached != Some(None),
                id: p.id,
                name: p.name,
                phone: false,
                state,
            }
        };
        let mut all: Vec<Device> = self.config.peers().into_iter().map(pc).collect();
        for p in s.phones.as_ref().map(phone::Phones::list).unwrap_or_default() {
            let id = format!("phone:{}", p.name);
            let state = match (&p.now, s.notes.get(&id)) {
                (Some((_, _, speed)), _) => {
                    let speed = speed.map(|s| format!(", {}/s", look::size(s))).unwrap_or_default();
                    format!("{}{speed}", if p.coming { "Receiving" } else { "Sending" })
                }
                (_, Some(n)) => n.text.clone(),
                _ if p.away => "Open its page to go on".into(),
                _ if p.waiting > 0 => format!("{} to save on the phone", look::plural(p.waiting, "file")),
                _ => "Connected".into(),
            };
            let moving = p.now.map(|(_, percent, _)| Moving { part: percent as f32 / 100.0, can_stop: false });
            all.push(Device { id, phone: true, state, online: !p.away, moving, retry: false, name: p.name });
        }
        all
    }

    pub fn view(&self) -> View {
        let mut s = self.state();
        let devices = self.devices(&mut s);
        if s.notice.as_ref().is_some_and(|(_, _, at)| at.elapsed() > SAID) {
            s.notice = None;
        }
        let name = |p: &PathBuf| p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned();
        let pending = match &s.pending[..] {
            [] => None,
            [one] => Some(name(one)),
            [first, rest @ ..] => Some(format!("{} and {} more", name(first), rest.len())),
        };
        View {
            devices,
            pending,
            pairing: s.pairing.clone(),
            setup: s.setup.clone(),
            notice: s.notice.as_ref().map(|(text, bad, _)| (text.clone(), *bad)),
        }
    }

    fn every_second(self: &Arc<Self>) {
        self.see_arrivals();
        let peers = self.config.peers();
        {
            let mut s = self.state();
            let new = peers.iter().any(|p| !s.online.contains_key(&p.id));
            s.online.retain(|id, _| peers.iter().any(|p| p.id == *id));
            if peers.is_empty() || (!new && s.checked.is_some_and(|t| t.elapsed() < CHECK)) {
                return;
            }
            s.checked = Some(Instant::now());
        }
        for peer in peers {
            self.spawn(move |c| {
                let found = c.config.identity().and_then(|id| net::dial(&c.config, &id, &peer, None));
                c.state().online.insert(peer.id, found.ok().map(|(_, via)| via));
            });
        }
    }

    fn see_arrivals(&self) {
        let Ok(inbox) = self.config.inbox() else { return };
        let now: Vec<(String, SystemTime)> = send::arrived(&self.config, &inbox).into_iter().map(|(name, when, _)| (name, when)).collect();
        let (text, item) = {
            let mut s = self.state();
            s.setup.inbox = inbox.clone();
            let before = s.known.replace((inbox.clone(), now.clone()));
            // What was in a folder that was just chosen is not new.
            let Some((_, before)) = before.filter(|(at, _)| *at == inbox) else { return };
            let new: Vec<&(String, SystemTime)> = now.iter().filter(|a| !before.contains(a)).collect();
            let text = match new[..] {
                [] => return,
                [one] => format!("{} arrived", one.0),
                _ => format!("{} arrived", look::plural(new.len(), "item")),
            };
            s.notice = Some((text.clone(), false, Instant::now()));
            (text, inbox.join(&new[0].0))
        };
        (self.tell)(Event::Tell(text, Some(item)));
    }

    /// What quitting would stop.
    pub fn unfinished(&self) -> Option<String> {
        let s = self.state();
        let phones = s.phones.as_ref().map(phone::Phones::list).unwrap_or_default();
        if !s.sending.is_empty() {
            Some("Something is still being sent".into())
        } else if !self.config.coming().is_empty() {
            Some("Something is still arriving".into())
        } else if let Some(p) = phones.iter().find(|p| p.now.is_some() || p.waiting > 0) {
            Some(format!("{} is not finished", p.name))
        } else {
            self.door.get().is_some_and(Door::working).then(|| "A command is still using pcsend".into())
        }
    }

    /// Says goodbye to every device, just before pcsend closes.
    pub fn leave(&self) {
        self.state().phones = None;
        pair::leave(&self.config);
    }

    // ---- Pairing
    pub fn pair(self: &Arc<Self>) {
        {
            let mut problem = None;
            let mut s = self.state();
            if s.phones.is_none() {
                let me = Arc::downgrade(self);
                let connected = move |name: &str| {
                    let (me, name) = (me.clone(), name.to_string());
                    // The phone is still being added, so this waits its turn.
                    std::thread::spawn(move || {
                        if let Some(c) = me.upgrade() {
                            c.stop_pairing();
                            c.say(format!("{name} connected"), false);
                        }
                    });
                };
                match phone::Phones::start(&self.config, connected) {
                    Ok(p) => s.phones = Some(p),
                    Err(_) => problem = Some("The web page can’t open, because another program uses pcsend’s port".to_string()),
                }
            }
            let link = s.phones.as_ref().map(|p| p.link.clone());
            s.pairing = Some(Pairing { link, problem, ..Pairing::default() });
        }
        self.new_code();
    }

    /// Shows a new code until a PC or phone uses it, or the pairing page is left.
    fn new_code(self: &Arc<Self>) {
        let code = Arc::new(pair::Code::new());
        let job = {
            let mut s = self.state();
            s.job += 1;
            let qr = s.phones.as_ref().map(|p| {
                p.set_code(Some(code.clone()));
                phone::qr(&p.link, &code.digits)
            });
            let Some(p) = &mut s.pairing else { return };
            (p.code, p.left, p.qr) = (Some(code.digits.clone()), 120, qr.unwrap_or_default());
            s.job
        };
        self.spawn(move |c| {
            let result = pair::host(&c.config, &code, |left| {
                let mut s = c.state();
                let current = s.job == job;
                if let Some(p) = s.pairing.as_mut().filter(|_| current) {
                    p.left = left.as_secs();
                }
                current
            });
            match result {
                Ok(peer) => c.paired(&peer),
                // It expired or was tried too often.
                Err(e) if e.kind == Kind::Pairing => {
                    if c.state().job == job {
                        c.new_code();
                    }
                }
                Err(e) => {
                    let mut s = c.state();
                    if s.job != job {
                        return;
                    }
                    if let Some(p) = &s.phones {
                        p.set_code(None);
                    }
                    if let Some(p) = &mut s.pairing {
                        (p.code, p.problem) = (None, Some(capital(&e.message)));
                        p.qr.clear();
                    }
                }
            }
        });
    }

    fn paired(&self, peer: &Peer) {
        self.stop_pairing();
        self.say(format!("{} connected. You can send both ways", peer.name), false);
    }

    pub fn stop_pairing(&self) {
        let mut s = self.state();
        s.job += 1;
        s.pairing = None;
        if let Some(p) = &s.phones {
            p.set_code(None);
        }
    }

    /// Enters the code of another PC.
    pub fn join(self: &Arc<Self>, code: String, address: String) {
        {
            let mut s = self.state();
            let Some(p) = s.pairing.as_mut().filter(|p| !p.busy) else { return };
            (p.busy, p.problem) = (true, None);
        }
        self.spawn(move |c| {
            let address = Some(address.as_str()).filter(|a| !a.is_empty());
            let e = match pair::join(&c.config, &code, address, None) {
                Ok(peer) => return c.paired(&peer),
                Err(e) => e,
            };
            let mut s = c.state();
            let Some(p) = &mut s.pairing else { return };
            p.busy = false;
            p.tries += 1;
            p.problem = Some(match (e.kind, address) {
                (Kind::DeviceOffline, None) => "No other app is showing a code. If one is, type its address below".into(),
                (Kind::DeviceOffline, Some(a)) => format!("Nothing answered at {a}"),
                (Kind::Pairing, _) if e.message == "wrong code" => "That code isn’t right. Check it in the other app".into(),
                _ => capital(&e.message),
            });
        });
    }

    pub fn disconnect(&self, id: &str) {
        if let Some(name) = id.strip_prefix("phone:") {
            if let Some(p) = &self.state().phones {
                p.disconnect(name);
            }
        } else if let Some(peer) = self.config.peers().into_iter().find(|p| p.id == id) {
            self.stop(id);
            pair::part(&self.config, &peer);
        }
    }

    // ---- Sending
    /// Files that wait until a device is chosen.
    pub fn hold(&self, files: Vec<PathBuf>) {
        let mut s = self.state();
        for f in files {
            if !s.pending.contains(&f) {
                s.pending.push(f);
            }
        }
    }

    /// Takes the files that wait.
    pub fn take_pending(&self) -> Vec<PathBuf> {
        std::mem::take(&mut self.state().pending)
    }

    pub fn retry(self: &Arc<Self>, id: &str) {
        let note = self.state().notes.remove(id);
        if let Some(n) = note.filter(|n| !n.failed.is_empty()) {
            self.send(id, n.failed);
        }
    }

    fn note(&self, id: &str, text: String, failed: Vec<PathBuf>) {
        self.state().notes.insert(id.into(), Note { text, at: Instant::now(), failed });
    }

    pub fn send(self: &Arc<Self>, id: &str, files: Vec<PathBuf>) {
        if files.is_empty() {
            return;
        }
        let id = id.to_string();
        if let Some(name) = id.strip_prefix("phone:").map(str::to_string) {
            self.spawn(move |c| {
                let result = match &c.state().phones {
                    Some(p) => p.offer(&name, &files),
                    None => Err(Error::new(Kind::DeviceOffline, format!("{name} is no longer connected"))),
                };
                if let Err(e) = result {
                    c.note(&id, capital(&e.message), vec![]);
                }
            });
            return;
        }
        let stop: Arc<AtomicBool> = Arc::default();
        let busy = {
            let mut s = self.state();
            let busy = s.sending.contains_key(&id);
            if !busy {
                s.notes.remove(&id);
                s.sending.insert(id.clone(), Sending { meter: Meter::default(), stop: stop.clone() });
            }
            busy
        };
        if busy {
            // They wait instead of getting lost.
            return self.hold(files);
        }
        self.spawn(move |c| {
            let mut last: Option<Instant> = None;
            let result = send::send(&c.config, &files, &id, None, false, &mut |done, total| {
                if stop.load(Ordering::SeqCst) {
                    return Err(Error::new(Kind::Interrupted, "the sender stopped"));
                }
                if last.is_none_or(|l| l.elapsed() > Duration::from_millis(40)) || done == total {
                    last = Some(Instant::now());
                    if let Some(x) = c.state().sending.get_mut(&id) {
                        x.meter.add(Instant::now(), done, total);
                    }
                }
                Ok(())
            });
            c.state().sending.remove(&id);
            match result {
                Ok(o) => {
                    let sent = match &o.saved[..] {
                        [one] => format!("{} sent", one.name),
                        all => format!("{} sent", look::plural(all.len(), "item")),
                    };
                    let left = match o.skipped.len() {
                        0 => String::new(),
                        n => format!(", {} left out", look::plural(n, "file")),
                    };
                    c.note(&id, sent + &left, vec![]);
                }
                Err(_) if stop.load(Ordering::SeqCst) => c.note(&id, "Stopped. Send it again to go on".into(), vec![]),
                Err(e) => c.note(&id, capital(&e.message), files),
            }
        });
    }

    pub fn stop(&self, id: &str) {
        if let Some(s) = self.state().sending.get(id) {
            s.stop.store(true, Ordering::SeqCst);
        }
    }

    // ---- Settings
    fn look_at_setup(&self) {
        let firewall = service::allowed();
        let warnings = service::public_network().into_iter().collect();
        let (menu, login, old_login) = (menu::is_on(), login::is_on(), !net::no_discovery() && service::starts_at_login());
        let mut s = self.state();
        (s.setup.firewall, s.setup.warnings) = (Some(firewall), warnings);
        (s.setup.menu, s.setup.login, s.setup.old_login) = (menu, login, old_login);
        s.setup.busy = false;
    }

    /// Lets other devices reach this PC. Windows asks for approval once, and not again after that.
    pub fn allow(self: &Arc<Self>) {
        if self.state().setup.firewall == Some(false) {
            self.change(service::allow);
        }
    }

    /// Changes the saved settings. False if that did not work.
    fn save(&self, change: impl FnOnce(&mut Settings)) -> bool {
        let saved = self.config.settings().and_then(|mut s| {
            change(&mut s);
            self.config.save_settings(&s)
        });
        saved.map_err(|e| self.say(capital(&e.message), true)).is_ok()
    }

    pub fn tray(&self) -> bool {
        self.state().setup.tray
    }

    pub fn set_tray(&self, on: bool) {
        if self.save(|s| s.tray = on) {
            self.state().setup.tray = on;
        }
    }

    pub fn receive(self: &Arc<Self>, on: bool) {
        if !self.save(|s| s.send_only = !on) {
            return;
        }
        self.config.set_send_only(!on);
        self.state().setup.receive = on;
        if on {
            self.allow();
        }
    }

    /// Changes something in Windows, which can ask for admin approval first.
    pub fn change(self: &Arc<Self>, work: fn() -> Result<()>) {
        if std::mem::replace(&mut self.state().setup.busy, true) {
            return;
        }
        self.spawn(move |c| {
            if let Err(e) = work() {
                c.say(capital(&e.message), true);
            }
            c.look_at_setup();
        });
    }

    pub fn save_to(&self, folder: PathBuf) {
        match service::save_to(&self.config, &folder) {
            Ok(full) => self.state().setup.inbox = full,
            Err(e) => self.say(capital(&e.message), true),
        }
    }
}
