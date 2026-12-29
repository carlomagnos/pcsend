//! The full-screen app that opens when pcsend is run without a command.
//!
//! Slow work runs on other threads, which report back with a `Msg`. Only this
//! file changes what is shown, and `view.rs` draws it.

use crate::config;
use crate::config::{Config, Peer};
use crate::door::Door;
use crate::error::{Error, Kind, Result, err};
use crate::look::{self, Meter};
use crate::picker::{Pick, Picker, Want};
use crate::send::Outcome;
use crate::text::{self, Got, Text};
use crate::{clip, menu, net, old, pair, phone, send, service, staging, view};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone, Copy, PartialEq)]
pub enum Online {
    Checking,
    /// The network it is reached over.
    Yes(&'static str),
    No,
}

pub struct Pc {
    pub peer: Peer,
    pub online: Online,
}

/// Something in the inbox.
#[derive(Clone, PartialEq)]
pub struct Arrival {
    pub name: String,
    pub folder: bool,
    pub size: u64,
    pub when: SystemTime,
}

/// What is cheap to look at, and looked at every second.
pub struct Local {
    inbox: PathBuf,
    arriving: bool,
    arrivals: Vec<Arrival>,
}

pub struct Setup {
    pub warnings: Vec<String>,
    pub firewall: bool,
    /// An older version still starts at login.
    pub old_login: bool,
    pub menu: bool,
}

/// Results carry the number of their job, so those of an abandoned one are ignored.
pub enum Msg {
    Local(Local),
    Online(String, Online),
    Setup(Setup),
    Progress(u64, u64, u64),
    Sent(u64, Result<Outcome>),
    Waiting(u64, Duration),
    /// Another PC entered the code shown here, or nobody did.
    Paired(u64, Result<Peer>),
    /// The code of another PC was entered here.
    Joined(u64, Result<Peer>),
    Phone(String),
    /// Chosen in Explorer.
    Files(Vec<PathBuf>),
    /// Text for this phone, and what to add when saying so.
    ForPhone(String, Text, &'static str),
    Said(Result<String>),
    Changed(Result<&'static str>),
}

#[derive(Clone, Copy, PartialEq)]
pub enum Tone {
    Good,
    Plain,
    Bad,
}

pub struct Sending {
    pub to: String,
    pub files: Vec<PathBuf>,
    pub meter: Meter,
    pub start: Instant,
    pub stopping: bool,
}

/// The Pair screen shows a code for others, and takes the code of another PC.
#[derive(Default)]
pub struct Pairing {
    pub code: Option<String>,
    pub left: Duration,
    /// Address of the page for phones, and a QR code with both the address and the code.
    pub link: Option<String>,
    pub qr: Vec<String>,
    /// What was typed here.
    pub typed: String,
    pub address: String,
    /// The address is being typed, not the code.
    pub at_address: bool,
    pub busy: bool,
    pub problem: Option<String>,
}

pub enum Screen {
    Home,
    /// Asks to remove what an older version does at login.
    OldLogin,
    Pick(Picker),
    Sending(Sending),
    Done(Outcome, Duration),
    Failed {
        to: String,
        files: Vec<PathBuf>,
        error: Error,
    },
    Pair(Pairing),
    Settings {
        row: usize,
        busy: Option<&'static str>,
    },
    /// Texts that arrived.
    Texts {
        row: usize,
        /// Lines of the text that are above the window.
        top: usize,
    },
}

pub struct App {
    pub config: Config,
    tx: Sender<Msg>,
    pub name: String,
    pub inbox: PathBuf,
    pub screen: Screen,
    pub row: usize,
    pub pcs: Vec<Pc>,
    /// Starts when something is paired for the first time.
    server: Option<phone::Phones>,
    pub phones: Vec<phone::View>,
    /// Files from the command line that still need a PC.
    pub files: Vec<PathBuf>,
    /// Why other PCs cannot send here, if they cannot.
    pub deaf: Option<String>,
    door: Option<Door>,
    pub arriving: bool,
    pub arrivals: Option<Vec<Arrival>>,
    /// Texts that arrived, the newest first.
    pub texts: Vec<Arc<Got>>,
    pub setup: Option<Setup>,
    pub notice: Option<(Tone, String, Instant)>,
    pub start: Instant,
    /// Rows a list has, set while drawing, for Page Up and Page Down.
    pub page: std::cell::Cell<usize>,
    checked: Option<Instant>,
    job: u64,
    stop: Arc<AtomicBool>,
    /// Already asked about the old login task.
    asked: bool,
    /// Already warned that closing stops something.
    sure: bool,
    pub quit: bool,
}

fn arrivals(config: &Config, inbox: &Path) -> Vec<Arrival> {
    let one = |(name, when, m): (String, SystemTime, std::fs::Metadata)| Arrival { name, folder: m.is_dir(), size: m.len(), when };
    send::arrived(config, inbox).into_iter().map(one).collect()
}

fn look_around(config: &Config) -> Result<Local> {
    let inbox = config.inbox()?;
    Ok(Local { arriving: staging::arriving(&config.home), arrivals: arrivals(config, &inbox), inbox })
}

impl App {
    pub fn new(config: Config, files: Vec<PathBuf>, tx: Sender<Msg>) -> Result<App> {
        Ok(App {
            name: config.name()?,
            inbox: config.inbox()?,
            pcs: config.peers().into_iter().map(|peer| Pc { peer, online: Online::Checking }).collect(),
            config,
            tx,
            screen: Screen::Home,
            row: 0,
            server: None,
            phones: vec![],
            files,
            deaf: None,
            door: None,
            arriving: false,
            arrivals: None,
            texts: vec![],
            setup: None,
            notice: None,
            start: Instant::now(),
            page: std::cell::Cell::new(10),
            checked: None,
            job: 0,
            stop: Arc::default(),
            asked: false,
            sure: false,
            quit: false,
        })
    }

    /// Runs something slow. The result comes back as a message.
    fn spawn(&self, work: impl FnOnce(&Config, &Sender<Msg>) + Send + 'static) {
        let (config, tx) = (self.config.clone(), self.tx.clone());
        std::thread::spawn(move || work(&config, &tx));
    }

    /// Stops the current job, and starts counting a new one.
    fn next_job(&mut self) -> (u64, Arc<AtomicBool>) {
        self.stop.store(true, Ordering::SeqCst);
        self.stop = Arc::default();
        self.job += 1;
        (self.job, self.stop.clone())
    }

    fn say(&mut self, tone: Tone, text: impl Into<String>) {
        self.notice = Some((tone, text.into(), Instant::now()));
    }

    fn home(&mut self) {
        self.next_job();
        if let Some(s) = &self.server {
            s.set_code(None);
        }
        self.screen = Screen::Home;
        self.checked = None;
    }

    fn check_pcs(&mut self) {
        self.checked = Some(Instant::now());
        for peer in self.pcs.iter().map(|p| p.peer.clone()) {
            self.spawn(move |config, tx| {
                let found = config.identity().and_then(|id| net::dial(config, &id, &peer, None));
                let online = found.map_or(Online::No, |(_, via)| Online::Yes(via));
                let _ = tx.send(Msg::Online(peer.id, online));
            });
        }
    }

    fn check_setup(&self) {
        self.spawn(|_, tx| {
            let firewall = service::allowed();
            let rule =
                (!firewall).then(|| "Windows Firewall does not allow pcsend here yet. Choose Allow in the firewall above".to_string());
            let warnings = rule.into_iter().chain(service::public_network()).collect();
            let setup = Setup { warnings, firewall, old_login: service::starts_at_login(), menu: menu::is_on() };
            let _ = tx.send(Msg::Setup(setup));
        });
    }

    /// Shows PCs that paired, also with a command, and drops those that closed pcsend.
    fn see_pcs(&mut self) {
        let peers = self.config.peers();
        if peers.iter().map(|p| &p.id).eq(self.pcs.iter().map(|p| &p.peer.id)) {
            return;
        }
        let known = |id: &str| self.pcs.iter().find(|p| p.peer.id == id).map(|p| p.online);
        let gone = self.pcs.iter().find(|p| peers.iter().all(|n| n.id != p.peer.id && n.name != p.peer.name)).map(|p| p.peer.name.clone());
        self.pcs = peers.into_iter().map(|peer| Pc { online: known(&peer.id).unwrap_or(Online::Checking), peer }).collect();
        self.row = self.row.min(self.last_row());
        self.checked = None;
        if let Some(name) = gone {
            self.say(Tone::Plain, format!("{name} disconnected. Pair again to send"));
        }
    }

    fn see_texts(&mut self) {
        let newest = |t: &[Arc<Got>]| t.first().map_or(0, |t| t.id);
        let before = newest(&self.texts);
        self.texts = self.config.texts();
        if newest(&self.texts) > before {
            let from = self.texts[0].from.clone();
            // The one that was selected stays selected.
            let new = self.texts.iter().take_while(|t| t.id > before).count();
            let on_home = matches!(self.screen, Screen::Home);
            if let Screen::Texts { row, .. } = &mut self.screen {
                *row = (*row + new).min(self.texts.len() - 1);
            }
            self.say(Tone::Good, format!("Text from {from}{}", if on_home { ". Press c to copy it" } else { " arrived" }));
        }
    }

    fn copy(&mut self, row: usize) {
        let Some(got) = self.texts.get(row).cloned() else { return };
        self.spawn(move |_, tx| {
            let done = clip::write(&got.text);
            let _ = tx.send(Msg::Said(done.map(|_| "Copied. Paste it anywhere".into())));
        });
    }

    fn save_text(&mut self, row: usize) {
        let Some(got) = self.texts.get(row) else { return };
        match text::save(&self.config, got) {
            Ok(path) => {
                self.arrivals = Some(arrivals(&self.config, &self.inbox));
                self.say(Tone::Good, format!("Saved as {}", path.file_name().unwrap_or_default().to_string_lossy()));
            }
            Err(e) => self.say(Tone::Bad, e.message),
        }
    }

    /// Sends what was copied to the device in this row. With `typed`, only if that is what was pasted.
    fn send_copied(&mut self, typed: Option<String>) {
        // With one device there is nothing to choose.
        let row = if self.last_row() == 1 { 0 } else { self.row };
        let phone = self.phone(row).map(|p| p.name.clone());
        let Some(to) = phone.clone().or_else(|| self.pcs.get(row).map(|p| p.peer.name.clone())) else {
            self.say(Tone::Plain, "Choose the device that should get the text first");
            return;
        };
        self.say(Tone::Plain, format!("Sending text to {to}"));
        self.spawn(move |config, tx| {
            let work = || {
                let text = clip::read()?;
                if typed.is_some_and(|t| !was_pasted(&t, &text.plain)) {
                    return err(Kind::Usage, "To send text, copy it and press v");
                }
                let had = text.html.is_some();
                let text = text.fit()?;
                let how = if had && text.html.is_none() { ", without formatting because it was too large" } else { "" };
                if phone.is_some() {
                    return Ok(Msg::ForPhone(to.clone(), text, how));
                }
                text::send(config, &text, &to, None).map(|_| Msg::Said(Ok(format!("Text sent to {to}{how}"))))
            };
            let _ = tx.send(work().unwrap_or_else(|e| Msg::Said(Err(e))));
        });
    }

    /// Many letters at once are text that was pasted, not keys. As keys they could close pcsend.
    fn pasted(&mut self, typed: String) {
        self.send_copied(Some(typed));
    }

    fn see_phones(&mut self) {
        self.phones = self.server.as_ref().map(phone::Phones::list).unwrap_or_default();
        self.row = self.row.min(self.last_row());
    }

    /// The home screen lists PCs, then phones, then pairing.
    pub fn last_row(&self) -> usize {
        self.pcs.len() + self.phones.len()
    }

    fn phone(&self, row: usize) -> Option<&phone::View> {
        row.checked_sub(self.pcs.len()).and_then(|i| self.phones.get(i))
    }

    /// Called again and again, also when nothing happened.
    pub fn tick(&mut self) {
        if self.notice.as_ref().is_some_and(|(_, _, at)| at.elapsed() > Duration::from_secs(8)) {
            self.notice = None;
        }
        self.see_phones();
        self.see_pcs();
        self.see_texts();
        self.sure &= self.unfinished().is_some();
        let idle = matches!(self.screen, Screen::Home | Screen::Pick(_));
        if idle && self.checked.is_none_or(|t| t.elapsed() > Duration::from_secs(20)) {
            self.check_pcs();
        }
    }

    pub fn message(&mut self, m: Msg) {
        match m {
            Msg::Local(l) => {
                self.arriving = l.arriving;
                // What was in a folder that was just chosen is not new.
                let same = std::mem::replace(&mut self.inbox, l.inbox.clone()) == l.inbox;
                if let Some(old) = self.arrivals.as_ref().filter(|_| same) {
                    let known = |a: &Arrival| old.iter().any(|o| (&o.name, o.when) == (&a.name, a.when));
                    let new: Vec<&Arrival> = l.arrivals.iter().filter(|a| !known(a)).collect();
                    match new[..] {
                        [] => {}
                        [one] => self.notice = Some((Tone::Good, format!("{} arrived", one.name), Instant::now())),
                        _ => self.notice = Some((Tone::Good, format!("{} arrived", look::plural(new.len(), "item")), Instant::now())),
                    }
                }
                self.arrivals = Some(l.arrivals);
            }
            Msg::Online(id, online) => {
                if let Some(p) = self.pcs.iter_mut().find(|p| p.peer.id == id) {
                    p.online = online;
                }
            }
            Msg::Setup(s) => {
                if s.old_login && matches!(self.screen, Screen::Home) && !std::mem::replace(&mut self.asked, true) {
                    self.screen = Screen::OldLogin;
                }
                self.setup = Some(s);
            }
            Msg::Files(files) => {
                for f in files {
                    if !self.files.contains(&f) {
                        self.files.push(f);
                    }
                }
                match self.screen {
                    // These go on, and the files wait on the home screen.
                    Screen::Sending(_) | Screen::Pair(_) => {
                        self.say(Tone::Plain, format!("{} chosen. Send them after this", look::plural(self.files.len(), "item")));
                    }
                    Screen::Home | Screen::OldLogin => {}
                    _ => self.home(),
                }
                come_forward();
            }
            Msg::Progress(job, done, total) if job == self.job => {
                if let Screen::Sending(s) = &mut self.screen {
                    s.meter.add(Instant::now(), done, total);
                }
            }
            Msg::Sent(job, result) if job == self.job => {
                let Screen::Sending(s) = std::mem::replace(&mut self.screen, Screen::Home) else { return };
                match result {
                    // It can be too late to stop.
                    Ok(o) => self.screen = Screen::Done(o, s.start.elapsed()),
                    Err(_) if s.stopping => {
                        self.home();
                        self.say(Tone::Plain, "Stopped. Send the same again to continue where it was");
                    }
                    Err(error) => self.screen = Screen::Failed { to: s.to, files: s.files, error },
                }
            }
            Msg::Waiting(job, new) if job == self.job => {
                if let Screen::Pair(p) = &mut self.screen {
                    p.left = new;
                }
            }
            Msg::Paired(job, Ok(peer)) | Msg::Joined(job, Ok(peer)) if job == self.job => {
                self.home();
                self.see_pcs();
                if let Some(i) = self.pcs.iter().position(|p| p.peer.id == peer.id) {
                    self.row = i;
                }
                self.say(Tone::Good, format!("{} connected. You can send files both ways", peer.name));
            }
            Msg::Paired(job, Err(e)) if job == self.job => {
                if e.kind == Kind::Pairing {
                    // It expired or was tried too often.
                    self.new_code();
                } else if let Screen::Pair(p) = &mut self.screen {
                    (p.code, p.problem) = (None, Some(e.message));
                    p.qr.clear();
                    if let Some(s) = &self.server {
                        s.set_code(None);
                    }
                }
            }
            Msg::Joined(job, Err(e)) if job == self.job => {
                if let Screen::Pair(p) = &mut self.screen {
                    (p.busy, p.typed) = (false, String::new());
                    p.problem = Some(match e.kind {
                        Kind::DeviceOffline if p.address.is_empty() => {
                            "No other PC is showing a code. If one is, press Tab and type its IP address".into()
                        }
                        Kind::DeviceOffline => format!("Nothing answered at {}", p.address),
                        Kind::Pairing if e.message == "wrong code" => "That code is not right. Check it on the other PC".into(),
                        _ => e.message,
                    });
                }
            }
            Msg::Phone(name) => {
                if matches!(self.screen, Screen::Pair(_)) {
                    self.home();
                }
                self.see_phones();
                if let Some(i) = self.phones.iter().position(|p| p.name == name) {
                    self.row = self.pcs.len() + i;
                }
                self.say(Tone::Good, format!("{name} connected. Press Enter to send to it, or send from it"));
            }
            Msg::ForPhone(name, text, how) => match self.server.as_ref().map(|s| s.offer_text(&name, text)) {
                Some(Ok(())) => self.say(Tone::Good, format!("Text sent to {name}{how}. Press Copy there")),
                Some(Err(e)) => self.say(Tone::Bad, e.message),
                None => {}
            },
            Msg::Said(Ok(text)) => self.say(Tone::Good, text),
            Msg::Said(Err(e)) => self.say(Tone::Bad, e.message),
            Msg::Changed(result) => {
                if let Screen::Settings { busy, .. } = &mut self.screen {
                    *busy = None;
                }
                match result {
                    Ok(text) => self.say(Tone::Good, text),
                    Err(e) => self.say(Tone::Bad, e.message),
                }
                self.check_setup();
            }
            Msg::Progress(..) | Msg::Sent(..) | Msg::Waiting(..) | Msg::Paired(..) | Msg::Joined(..) => {}
        }
    }

    pub fn send(&mut self, to: String, files: Vec<PathBuf>) {
        let (job, stop) = self.next_job();
        self.files.clear();
        let sending = Sending { to: to.clone(), files: files.clone(), meter: Meter::default(), start: Instant::now(), stopping: false };
        self.screen = Screen::Sending(sending);
        self.spawn(move |config, tx| {
            let mut last: Option<Instant> = None;
            let result = send::send(config, &files, &to, None, false, &mut |done, total| {
                if stop.load(Ordering::SeqCst) {
                    return err(Kind::Interrupted, "the sender stopped");
                }
                if last.is_none_or(|l| l.elapsed() > Duration::from_millis(40)) || done == total {
                    last = Some(Instant::now());
                    let _ = tx.send(Msg::Progress(job, done, total));
                }
                Ok(())
            });
            let _ = tx.send(Msg::Sent(job, result));
        });
    }

    /// What closing would stop.
    fn unfinished(&self) -> Option<String> {
        let phone =
            self.phones.iter().find(|p| p.now.is_some() || p.waiting > 0 || p.texts > 0).map(|p| format!("{} is not finished", p.name));
        let arriving = || self.arriving.then(|| "Something is still arriving".to_string());
        let command = || self.door.as_ref().is_some_and(Door::working).then(|| "A command is still using pcsend".to_string());
        phone.or_else(arriving).or_else(command)
    }

    /// Closing forgets every device, so it asks once while something is on its way.
    fn close(&mut self) {
        match self.unfinished() {
            Some(what) if !std::mem::replace(&mut self.sure, true) => self.say(Tone::Bad, format!("{what}. Press q again to close anyway")),
            _ => self.quit = true,
        }
    }

    fn pair(&mut self) {
        let mut p = Pairing::default();
        if self.server.is_none() {
            let tx = self.tx.clone();
            match phone::Phones::start(&self.config, move |name| drop(tx.send(Msg::Phone(name.into())))) {
                Ok(s) => self.server = Some(s),
                Err(_) => p.problem = Some("Phones cannot connect. Is pcsend already open in another window?".into()),
            }
        }
        if let Some(s) = &self.server {
            p.link = Some(s.link.clone());
        }
        self.screen = Screen::Pair(p);
        self.new_code();
    }

    /// Shows a new code and waits for a PC or a phone to use it. What was typed stays.
    fn new_code(&mut self) {
        let code = Arc::new(pair::Code::new());
        let (job, stop) = self.next_job();
        let Screen::Pair(p) = &mut self.screen else { return };
        // Entering a code on another PC belonged to the last job.
        (p.code, p.left, p.busy) = (Some(code.digits.clone()), Duration::from_secs(120), false);
        if let Some(s) = &self.server {
            s.set_code(Some(code.clone()));
            p.qr = phone::qr(&s.link, &code.digits);
        }
        self.spawn(move |config, tx| {
            let mut last = u64::MAX;
            let result = pair::host(config, &code, |left| {
                if left.as_secs() != last {
                    last = left.as_secs();
                    let _ = tx.send(Msg::Waiting(job, left));
                }
                !stop.load(Ordering::SeqCst)
            });
            let _ = tx.send(Msg::Paired(job, result));
        });
    }

    fn join(&mut self) {
        let job = self.job;
        let Screen::Pair(p) = &mut self.screen else { return };
        (p.busy, p.problem) = (true, None);
        let (code, address) = (p.typed.clone(), p.address.clone());
        self.spawn(move |config, tx| {
            let address = Some(address.as_str()).filter(|a| !a.is_empty());
            let _ = tx.send(Msg::Joined(job, pair::join(config, &code, address, None)));
        });
    }

    fn change(&mut self, doing: &'static str, work: impl FnOnce(&Config) -> Result<&'static str> + Send + 'static) {
        if let Screen::Settings { busy, .. } = &mut self.screen {
            *busy = Some(doing);
        }
        self.spawn(move |config, tx| {
            let result = work(config);
            // The list shows the new state together with the message.
            if let Ok(l) = look_around(config) {
                let _ = tx.send(Msg::Local(l));
            }
            let _ = tx.send(Msg::Changed(result));
        });
    }

    fn set(&mut self, row: usize) {
        let (firewall, on_menu) = self.setup.as_ref().map_or((false, false), |s| (s.firewall, s.menu));
        match row {
            1 | 2 if self.setup.is_none() => {}
            1 if firewall => self.change("Waiting for Windows to ask for admin approval", |_| {
                service::disallow().map(|_| "Removed the firewall rule. Other devices cannot reach this PC")
            }),
            1 => self.change("Waiting for Windows to ask for admin approval", |_| {
                service::allow().map(|_| "Ready. Other devices can reach this PC")
            }),
            2 if on_menu => self.change("Changing the menu", |_| menu::remove().map(|_| "Removed from the right-click menu")),
            2 => self.change("Changing the menu", |_| menu::add().map(|_| "Right-click a file in Explorer and choose Send with pcsend")),
            _ => {
                self.screen =
                    Screen::Pick(Picker::new("", Want::Folder, self.inbox.ancestors().find(|p| p.is_dir()).map(Path::to_path_buf)))
            }
        }
    }

    fn save_to(&mut self, folder: PathBuf) {
        let result = service::check_folder(&folder).and_then(|full| {
            // Finds out now if Windows allows it.
            staging::create(&full, "try")?;
            staging::tidy(&full, "try");
            let mut settings = self.config.settings()?;
            settings.inbox = (config::downloads().ok().as_ref() != Some(&full)).then(|| full.clone());
            self.config.save_settings(&settings)?;
            Ok(full)
        });
        match result {
            Ok(full) => {
                self.arrivals = Some(arrivals(&self.config, &full));
                self.say(Tone::Good, format!("Files are saved to {} from now on", full.display()));
                self.inbox = full;
                self.screen = Screen::Settings { row: 0, busy: None };
            }
            Err(e) => {
                if let Screen::Pick(p) = &mut self.screen {
                    p.problem = Some(e.message);
                }
            }
        }
    }

    fn open_inbox(&mut self) {
        let open = std::fs::create_dir_all(&self.inbox).and_then(|_| std::process::Command::new("explorer.exe").arg(&self.inbox).spawn());
        if let Err(e) = open {
            self.say(Tone::Bad, format!("Cannot open {}: {e}", self.inbox.display()));
        }
    }

    fn send_to_phone(&mut self, to: &str, files: Vec<PathBuf>) {
        let Some(server) = &self.server else { return };
        match server.offer(to, &files) {
            Ok(()) => {
                self.files.clear();
                self.home();
                self.see_phones();
                self.say(Tone::Good, format!("Sending {} to {to}. Save them there", look::plural(files.len(), "file")));
            }
            Err(e) => {
                self.home();
                self.say(Tone::Bad, e.message);
            }
        }
    }

    /// Goes on with the device in this row, or to pairing.
    fn choose(&mut self) {
        if let Some(to) = self.phone(self.row).map(|p| p.name.clone()) {
            match self.files.is_empty() {
                true => self.screen = Screen::Pick(Picker::new(&to, Want::Files, first_folder())),
                false => self.send_to_phone(&to, self.files.clone()),
            }
            return;
        }
        let Some(to) = self.pcs.get(self.row).map(|p| p.peer.name.clone()) else {
            self.pair();
            return;
        };
        if self.files.is_empty() {
            self.screen = Screen::Pick(Picker::new(&to, Want::Anything, first_folder()));
        } else {
            self.send(to, self.files.clone());
        }
    }

    pub fn key(&mut self, k: KeyEvent) {
        if k.kind == KeyEventKind::Release {
            return;
        }
        let (screen, said) = (std::mem::discriminant(&self.screen), self.notice.as_ref().map(|n| n.2));
        self.press(k);
        // A message belongs to the screen where it appeared.
        if screen != std::mem::discriminant(&self.screen) && said == self.notice.as_ref().map(|n| n.2) {
            self.notice = None;
        }
    }

    fn press(&mut self, k: KeyEvent) {
        if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
            self.stop.store(true, Ordering::SeqCst);
            self.quit = true;
            return;
        }
        let step = |row: usize, count: usize| match k.code {
            KeyCode::Up => (row + count - 1) % count,
            KeyCode::Down => (row + 1) % count,
            _ => row,
        };
        match &mut self.screen {
            Screen::Home => {
                self.row = step(self.row, self.last_row() + 1);
                match k.code {
                    KeyCode::Enter => self.choose(),
                    KeyCode::Char('p') => self.pair(),
                    KeyCode::Char('v') => self.send_copied(None),
                    KeyCode::Char('c') => self.copy(0),
                    KeyCode::Char('t') if !self.texts.is_empty() => self.screen = Screen::Texts { row: 0, top: 0 },
                    KeyCode::Char('o') => self.open_inbox(),
                    KeyCode::Char('s') => self.screen = Screen::Settings { row: 0, busy: None },
                    KeyCode::Char('x') | KeyCode::Delete => {
                        if let Some(peer) = self.pcs.get(self.row).map(|p| p.peer.clone()) {
                            pair::part(&self.config, &peer);
                            self.pcs.retain(|p| p.peer.id != peer.id);
                            self.row = self.row.min(self.last_row());
                            self.say(Tone::Plain, format!("{} disconnected", peer.name));
                        } else if let Some(name) = self.phone(self.row).map(|p| p.name.clone()) {
                            self.server.iter().for_each(|s| s.disconnect(&name));
                            self.see_phones();
                            self.say(Tone::Plain, format!("{name} disconnected"));
                        }
                    }
                    KeyCode::Esc if !self.files.is_empty() => self.files.clear(),
                    KeyCode::Char('q') | KeyCode::Esc => self.close(),
                    _ => {}
                }
            }
            Screen::OldLogin => match k.code {
                KeyCode::Char('y') | KeyCode::Enter => {
                    self.screen = Screen::Settings { row: 1, busy: None };
                    self.change("Waiting for Windows to ask for admin approval", |_| {
                        service::forget_login().map(|_| "Done. pcsend no longer starts at login")
                    });
                }
                KeyCode::Char('n') | KeyCode::Esc => self.screen = Screen::Home,
                _ => {}
            },
            Screen::Pick(p) => match p.key(k, self.page.get()) {
                Pick::Nothing => {}
                Pick::Back if p.want == Want::Folder => self.screen = Screen::Settings { row: 0, busy: None },
                Pick::Back => self.screen = Screen::Home,
                Pick::Send(files) => {
                    let (to, want) = (p.to.clone(), p.want);
                    match want {
                        Want::Anything => self.send(to, files),
                        Want::Files => self.send_to_phone(&to, files),
                        Want::Folder => files.into_iter().take(1).for_each(|f| self.save_to(f)),
                    }
                }
            },
            Screen::Sending(s) => {
                if k.code == KeyCode::Esc && s.stopping {
                    self.home();
                } else if k.code == KeyCode::Esc {
                    s.stopping = true;
                    self.stop.store(true, Ordering::SeqCst);
                }
            }
            Screen::Done(o, _) => match k.code {
                KeyCode::Char('s') => {
                    let to = o.device.clone();
                    self.screen = Screen::Pick(Picker::new(&to, Want::Anything, first_folder()));
                }
                KeyCode::Enter | KeyCode::Esc => self.home(),
                KeyCode::Char('q') => self.close(),
                _ => {}
            },
            Screen::Failed { to, files, .. } => match k.code {
                KeyCode::Enter => {
                    let (to, files) = (to.clone(), std::mem::take(files));
                    self.send(to, files);
                }
                KeyCode::Esc => self.home(),
                KeyCode::Char('q') => self.close(),
                _ => {}
            },
            Screen::Pair(p) => match k.code {
                KeyCode::Esc if !p.typed.is_empty() && !p.busy => p.typed.clear(),
                KeyCode::Esc => self.home(),
                _ if p.busy => {}
                KeyCode::Tab => p.at_address = !p.at_address,
                KeyCode::Backspace => drop(if p.at_address { p.address.pop() } else { p.typed.pop() }),
                KeyCode::Char(c) if p.at_address => {
                    if (c.is_ascii_digit() || c == '.') && p.address.len() < 15 {
                        p.address.push(c);
                    }
                }
                KeyCode::Char(c) if c.is_ascii_digit() && p.typed.len() < 6 => {
                    p.typed.push(c);
                    p.problem = None;
                    if p.typed.len() == 6 {
                        self.join();
                    }
                }
                KeyCode::Enter => p.at_address = false,
                _ => {}
            },
            Screen::Texts { row, top } => {
                let before = *row;
                *row = step(*row, self.texts.len().max(1));
                if *row != before {
                    *top = 0;
                }
                let at = *row;
                match k.code {
                    KeyCode::PageDown => *top += self.page.get(),
                    KeyCode::PageUp => *top = top.saturating_sub(self.page.get()),
                    KeyCode::Char('c') | KeyCode::Enter => self.copy(at),
                    KeyCode::Char('s') => self.save_text(at),
                    KeyCode::Char('x') | KeyCode::Delete => {
                        if let Some(t) = self.texts.get(at) {
                            self.config.remove_text(t.id);
                            self.texts.remove(at);
                        }
                        self.screen = match self.texts.len() {
                            0 => Screen::Home,
                            n => Screen::Texts { row: at.min(n - 1), top: 0 },
                        };
                    }
                    KeyCode::Esc => self.screen = Screen::Home,
                    _ => {}
                }
            }
            Screen::Settings { row, busy } => {
                *row = step(*row, 3);
                let row = *row;
                match k.code {
                    KeyCode::Esc => self.screen = Screen::Home,
                    KeyCode::Char('o') => self.open_inbox(),
                    KeyCode::Enter | KeyCode::Char(' ') if busy.is_none() => self.set(row),
                    _ => {}
                }
            }
        }
    }

    fn busy(&self) -> bool {
        matches!(&self.screen, Screen::Sending(_) | Screen::Pair(_) | Screen::Settings { busy: Some(_), .. })
    }

    fn percent(&self) -> Option<u64> {
        match &self.screen {
            Screen::Sending(s) if s.meter.total > 0 => Some(s.meter.percent()),
            _ => None,
        }
    }
}

/// Terminals leave out or change line ends and spaces when they paste.
fn was_pasted(typed: &str, copied: &str) -> bool {
    let bare = |s: &str| s.chars().filter(|c| !c.is_whitespace() && !c.is_control()).collect::<String>();
    let typed = bare(typed);
    !typed.is_empty() && bare(copied).starts_with(&typed)
}

/// The letters of a paste, if these keys are one.
fn paste(keys: &[KeyEvent]) -> Option<String> {
    let letter = |k: &KeyEvent| match k.code {
        KeyCode::Char(c) if k.kind == KeyEventKind::Press && !k.modifiers.contains(KeyModifiers::CONTROL) => Some(c),
        _ => None,
    };
    let text: String = keys.iter().filter_map(letter).collect();
    let first = text.chars().next()?;
    // A held key repeats one letter.
    (text.chars().count() > 3 && text.chars().any(|c| c != first)).then_some(text)
}

/// Where the person is, unless the program was started from its own folder.
fn first_folder() -> Option<PathBuf> {
    let here = std::env::current_dir().ok()?;
    let own = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    let windows = std::env::var_os("WINDIR").map(PathBuf::from);
    if own.as_ref() == Some(&here) || windows.is_some_and(|w| here.starts_with(w)) {
        return std::env::var_os("USERPROFILE").map(PathBuf::from);
    }
    Some(here)
}

/// Shows this window in front of the others.
fn come_forward() {
    use windows_sys::Win32::System::Console::GetConsoleWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GA_ROOTOWNER, GetAncestor, IsIconic, SW_RESTORE, SetForegroundWindow, ShowWindow};
    // SAFETY: takes only window handles, and Windows ignores ones that are not valid.
    unsafe {
        // Windows Terminal owns the hidden window that a program sees as its own.
        let window = GetAncestor(GetConsoleWindow(), GA_ROOTOWNER);
        if IsIconic(window) != 0 {
            ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window);
    }
}

pub fn run(config: Config, files: Vec<PathBuf>) -> Result<()> {
    let (tx, rx) = channel();
    let files_in = std::sync::Mutex::new(tx.clone());
    let closing = |_| Error::new(Kind::Interrupted, "pcsend is closing");
    let on_files = move |files| files_in.lock().unwrap().send(Msg::Files(files)).map_err(closing);
    let door = Door::open(&config, Arc::new(on_files))?;
    let receiver = service::Receiver::start(&config);
    pair::leave_with_the_window(&config);
    let mut app = App::new(config, files, tx.clone())?;
    app.door = Some(door);
    app.deaf = receiver.as_ref().err().map(|e| e.message.clone());
    app.check_setup();
    app.spawn(|config, _| {
        old::clean(config);
        // An entry from an older version gets what is new in this one, such as the icon.
        if menu::is_on() {
            let _ = menu::add();
        }
    });
    app.spawn(|config, tx| {
        while look_around(config).is_ok_and(|l| tx.send(Msg::Local(l)).is_ok()) {
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    let screen = |e: std::io::Error| Error::new(Kind::Setup, format!("cannot use this terminal: {e}"));
    let mut terminal = ratatui::try_init().map_err(screen)?;
    let result = show(&mut terminal, &mut app, &rx);
    ratatui::restore();
    print!("{}", look::taskbar(None));
    let _ = std::io::stdout().flush();
    pair::leave(&app.config);
    result.map_err(screen)
}

fn show(terminal: &mut ratatui::DefaultTerminal, app: &mut App, rx: &Receiver<Msg>) -> std::io::Result<()> {
    let (mut shown, mut pasting) = (None, None);
    while !app.quit {
        rx.try_iter().for_each(|m| app.message(m));
        app.tick();
        terminal.draw(|f| view::draw(f, app))?;
        if app.percent() != shown {
            shown = app.percent();
            print!("{}", look::taskbar(shown));
            std::io::stdout().flush()?;
        }
        let mut wait = Duration::from_millis(if app.busy() { 50 } else { 120 });
        let mut keys = vec![];
        // Takes everything that is waiting, so held keys and dropped files stay quick.
        while !app.quit && event::poll(wait)? {
            match event::read()? {
                // Here letters are commands, so it first looks if they are a paste. That arrives within a moment.
                Event::Key(k) if matches!(app.screen, Screen::Home) => {
                    keys.push(k);
                    wait = Duration::from_millis(8);
                    continue;
                }
                Event::Key(k) => app.key(k),
                Event::Paste(t) => match &mut app.screen {
                    Screen::Pick(p) => p.paste(&t),
                    Screen::Home => app.pasted(t),
                    _ => {}
                },
                _ => {}
            }
            wait = Duration::ZERO;
        }
        if !keys.is_empty() {
            let now = Instant::now();
            let more = pasting.take().filter(|t: &Instant| now.duration_since(*t) < Duration::from_millis(300));
            match paste(&keys) {
                // The rest of a long paste.
                _ if more.is_some() => pasting = Some(now),
                Some(text) => {
                    pasting = Some(now);
                    app.pasted(text);
                }
                None => keys.into_iter().for_each(|k| app.key(k)),
            }
            wait = Duration::ZERO;
        }
        if wait > Duration::ZERO
            && let Screen::Pick(p) = &mut app.screen
        {
            p.pause();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(files: &[&str]) -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::at(dir.path().into());
        config.add_peer(Peer { id: "1".into(), name: "laptop".into(), fingerprint: String::new(), addresses: vec![] });
        let app = App::new(config, files.iter().map(PathBuf::from).collect(), channel().0).unwrap();
        (dir, app)
    }

    fn press(a: &mut App, codes: &[KeyCode]) {
        codes.iter().for_each(|c| a.key(KeyEvent::new(*c, KeyModifiers::NONE)));
    }

    fn outcome() -> Outcome {
        Outcome { saved: vec![], device: "laptop".into(), via: "lan".into(), files: 1, bytes: 1, bytes_sent: 1, skipped: vec![] }
    }

    fn local(names: &[&str]) -> Msg {
        let one = |n: &&str| Arrival { name: n.to_string(), folder: false, size: 1, when: SystemTime::UNIX_EPOCH };
        Msg::Local(Local { inbox: PathBuf::new(), arriving: false, arrivals: names.iter().map(one).collect() })
    }

    #[test]
    fn a_pc_can_be_disconnected() {
        let (_dir, mut a) = app(&[]);
        press(&mut a, &[KeyCode::Char('x')]);
        assert!(a.pcs.is_empty() && a.config.peers().is_empty());
        // Only pairing is left to choose.
        press(&mut a, &[KeyCode::Char('x'), KeyCode::Down, KeyCode::Enter]);
        assert!(matches!(&a.screen, Screen::Pair(p) if p.code.is_some()));
    }

    #[test]
    fn files_from_the_command_line_only_need_a_pc() {
        let (_dir, mut a) = app(&["a.txt"]);
        press(&mut a, &[KeyCode::Enter]);
        assert!(matches!(&a.screen, Screen::Sending(s) if s.to == "laptop" && s.files == [PathBuf::from("a.txt")]));
    }

    #[test]
    fn files_from_explorer_are_collected() {
        let (_dir, mut a) = app(&[]);
        press(&mut a, &[KeyCode::Char('s')]);
        // Explorer hands over one at a time.
        for f in ["a.txt", "b.txt", "a.txt"] {
            a.message(Msg::Files(vec![f.into()]));
        }
        assert!(matches!(a.screen, Screen::Home));
        press(&mut a, &[KeyCode::Enter]);
        assert!(matches!(&a.screen, Screen::Sending(s) if s.files == [PathBuf::from("a.txt"), PathBuf::from("b.txt")]));
        // A running transfer goes on, and the next files wait.
        a.message(Msg::Files(vec!["c.txt".into()]));
        assert!(matches!(a.screen, Screen::Sending(_)) && a.files.len() == 1);
    }

    #[test]
    fn the_old_login_task_is_asked_about_once() {
        let (_dir, mut a) = app(&[]);
        let setup = || Msg::Setup(Setup { warnings: vec![], firewall: true, old_login: true, menu: false });
        a.message(setup());
        assert!(matches!(a.screen, Screen::OldLogin));
        press(&mut a, &[KeyCode::Char('n')]);
        a.message(setup());
        assert!(matches!(a.screen, Screen::Home));
    }

    #[test]
    fn stopping_and_old_results() {
        let (_dir, mut a) = app(&[]);
        a.send("laptop".into(), vec!["a.txt".into()]);
        let first = a.job;
        press(&mut a, &[KeyCode::Esc]);
        assert!(a.stop.load(Ordering::SeqCst) && matches!(&a.screen, Screen::Sending(s) if s.stopping));
        a.message(Msg::Sent(first, err(Kind::Interrupted, "the sender stopped")));
        assert!(matches!(a.screen, Screen::Home) && a.notice.as_ref().unwrap().1.starts_with("Stopped"));

        a.send("laptop".into(), vec!["a.txt".into()]);
        // The first one does not disturb the second.
        a.message(Msg::Sent(first, Ok(outcome())));
        assert!(matches!(a.screen, Screen::Sending(_)));
        // If everything had arrived before it could stop, it says so.
        press(&mut a, &[KeyCode::Esc]);
        a.message(Msg::Sent(a.job, Ok(outcome())));
        assert!(matches!(a.screen, Screen::Done(..)));
    }

    #[test]
    fn failed_transfers_can_be_tried_again() {
        let (_dir, mut a) = app(&[]);
        a.send("laptop".into(), vec!["a.txt".into()]);
        a.message(Msg::Sent(a.job, err(Kind::DeviceOffline, "no answer")));
        press(&mut a, &[KeyCode::Enter]);
        assert!(matches!(&a.screen, Screen::Sending(s) if s.files == [PathBuf::from("a.txt")]));
    }

    #[test]
    fn codes_take_only_digits_and_a_wrong_one_can_be_typed_again() {
        let (_dir, mut a) = app(&[]);
        a.screen = Screen::Pair(Pairing::default());
        // An address nobody else uses, so this test never searches the network.
        press(&mut a, &[KeyCode::Tab]);
        "300.1".chars().for_each(|c| press(&mut a, &[KeyCode::Char(c)]));
        press(&mut a, &[KeyCode::Enter]);
        "4x8 2-913".chars().for_each(|c| press(&mut a, &[KeyCode::Char(c)]));
        assert!(matches!(&a.screen, Screen::Pair(p) if p.busy && p.typed == "482913"));
        a.message(Msg::Joined(a.job, err(Kind::Pairing, "wrong code")));
        assert!(matches!(&a.screen, Screen::Pair(p) if !p.busy && p.typed.is_empty() && p.problem.is_some()));
    }

    #[test]
    fn closing_while_a_phone_sends_asks_once() {
        let (_dir, mut a) = app(&[]);
        a.phones = vec![phone::View {
            name: "iPhone".into(),
            away: false,
            arrived: 0,
            sent: 0,
            waiting: 0,
            texts: 0,
            now: Some(("a.mov".into(), 5, None)),
        }];
        press(&mut a, &[KeyCode::Char('q')]);
        assert!(!a.quit && a.notice.is_some());
        press(&mut a, &[KeyCode::Char('q')]);
        assert!(a.quit);
    }

    #[test]
    fn the_folder_for_files_can_be_changed() {
        let (dir, mut a) = app(&[]);
        let new = dir.path().join("new");
        std::fs::create_dir(&new).unwrap();
        a.inbox = dir.path().into();
        press(&mut a, &[KeyCode::Char('s'), KeyCode::Enter, KeyCode::Down, KeyCode::Enter]);
        assert!(matches!(&a.screen, Screen::Pick(p) if p.dir.as_ref() == Some(&new)));
        press(&mut a, &[KeyCode::Enter]);
        assert!(matches!(a.screen, Screen::Settings { .. }));
        assert_eq!((a.config.inbox().unwrap(), &a.inbox), (new.clone(), &new));
        // Going back changes nothing.
        press(&mut a, &[KeyCode::Enter, KeyCode::Esc]);
        assert!(matches!(a.screen, Screen::Settings { .. }) && a.inbox == new);
    }

    #[test]
    fn texts_are_shown_saved_and_removed() {
        let (dir, mut a) = app(&[]);
        a.inbox = dir.path().join("in");
        a.config.save_settings(&config::Settings { inbox: Some(a.inbox.clone()), ..Default::default() }).unwrap();
        press(&mut a, &[KeyCode::Char('t')]);
        assert!(matches!(a.screen, Screen::Home), "nothing to show");
        a.config.add_text("iPhone", Text::new("one".into(), None));
        a.see_texts();
        assert_eq!(a.notice.as_ref().unwrap().1, "Text from iPhone. Press c to copy it");
        press(&mut a, &[KeyCode::Char('t')]);
        // The one being read stays selected.
        a.config.add_text("laptop", Text::new("two".into(), None));
        a.see_texts();
        assert!(matches!(a.screen, Screen::Texts { row: 1, .. }));
        press(&mut a, &[KeyCode::Char('s'), KeyCode::Char('x')]);
        assert_eq!(std::fs::read_to_string(a.inbox.join("Text from iPhone.md")).unwrap(), "one");
        assert!(a.texts.len() == 1 && a.config.texts()[0].from == "laptop");
        press(&mut a, &[KeyCode::Char('x')]);
        assert!(matches!(a.screen, Screen::Home) && a.config.texts().is_empty());
    }

    #[test]
    fn pasted_letters_are_not_commands() {
        let keys = |s: &str| s.chars().map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)).collect::<Vec<_>>();
        assert_eq!(paste(&keys("quit x")).as_deref(), Some("quit x"));
        assert!(paste(&keys("qqqqqq")).is_none() && paste(&keys("pq")).is_none());
        assert!(was_pasted("- one- two", "- one\n- two\nthree") && !was_pasted(r"C:\file", "secret") && !was_pasted(" ", "x"));
    }

    #[test]
    fn phones_are_in_the_list() {
        let (_dir, mut a) = app(&[]);
        a.phones = vec![phone::View { name: "iPhone".into(), away: false, arrived: 0, sent: 0, waiting: 0, texts: 0, now: None }];
        press(&mut a, &[KeyCode::Down, KeyCode::Enter]);
        assert!(matches!(&a.screen, Screen::Pick(p) if p.to == "iPhone" && p.want == Want::Files));
        press(&mut a, &[KeyCode::Esc, KeyCode::Down, KeyCode::Down]);
        assert_eq!(a.row, 0);
    }

    #[test]
    fn an_expired_code_is_replaced_and_a_used_one_closes_the_screen() {
        let (_dir, mut a) = app(&[]);
        a.screen = Screen::Pair(Pairing::default());
        a.new_code();
        press(&mut a, &[KeyCode::Char('4')]);
        let old = a.job;
        a.message(Msg::Paired(old, err(Kind::Pairing, "nobody entered the code in time")));
        assert!(matches!(&a.screen, Screen::Pair(p) if p.code.is_some() && p.typed == "4") && a.job > old);
        a.message(Msg::Phone("iPhone".into()));
        assert!(matches!(a.screen, Screen::Home) && a.notice.as_ref().unwrap().1.starts_with("iPhone connected"));
    }

    #[test]
    fn arrivals_and_pairings_are_noticed() {
        let (_dir, mut a) = app(&[]);
        a.inbox = PathBuf::new();
        // What was there when the app opened is not news.
        a.message(local(&["old.txt"]));
        assert!(a.notice.is_none());
        a.message(local(&["old.txt", "new.txt"]));
        assert_eq!(a.notice.as_ref().unwrap().1, "new.txt arrived");
        // It stays while this screen does.
        press(&mut a, &[KeyCode::Down]);
        assert!(a.notice.is_some());
        press(&mut a, &[KeyCode::Char('p')]);
        assert!(a.notice.is_none());
        press(&mut a, &[KeyCode::Esc]);
        a.message(Msg::Online("1".into(), Online::Yes("lan")));
        let other = Peer { id: "2".into(), name: "tv".into(), fingerprint: String::new(), addresses: vec![] };
        a.config.add_peer(other);
        a.see_pcs();
        assert!(a.pcs.len() == 2 && a.pcs[0].online == Online::Yes("lan") && a.pcs[1].online == Online::Checking);
        // It closed pcsend.
        a.config.remove_peer("2");
        a.see_pcs();
        assert!(a.pcs.len() == 1 && a.notice.as_ref().unwrap().1.starts_with("tv disconnected"));
    }
}
