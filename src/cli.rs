//! Commands, output and exit codes.

use crate::config::{Config, Peer};
use crate::door::{self, Answer, Call, Door};
use crate::error::{Error, Kind, Result, err};
use crate::look::{self, DONE, OFF, ON, Paint, Progress, paint, plural, size};
use crate::phone::{self, Phones};
use crate::text::{self, Text};
use crate::{app, clip, menu, net, old, pair, send, service, staging};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const EXIT_CODES: &str = "Exit codes:
  0  done                       7  data arrived damaged (retry)
  1  internal error             8  interrupted (retry, it continues)
  2  wrong usage                9  refused by the other PC
  3  the other PC is offline   10  pairing failed
  4  not paired                11  setup problem
  5  cannot read the source    12  busy (retry later)
  6  the other disk is full";

const STYLES: clap::builder::Styles = {
    use clap::builder::styling::{AnsiColor, Styles};
    Styles::styled()
        .header(AnsiColor::Cyan.on_default().bold())
        .usage(AnsiColor::Cyan.on_default().bold())
        .literal(AnsiColor::Cyan.on_default())
};

#[derive(Parser)]
#[command(version, about, after_help = EXIT_CODES, styles = STYLES)]
#[command(before_help = "Run pcsend without a command to open the app")]
struct Cli {
    /// Print one JSON object instead of text
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Send files or folders to a connected PC
    Send(SendArgs),
    /// Send text to a connected PC, ready to paste there. Use - to read it from another command
    Text(TextArgs),
    /// List connected PCs and whether they are online
    Devices,
    /// Add "Send with pcsend" to the right-click menu in Explorer
    Menu(MenuArgs),
    /// Connect a phone or PC: run without a code on one, then with its code on the other
    Pair(PairArgs),
    /// Let other devices reach this PC while pcsend is open. Windows asks for admin approval
    Firewall(FirewallArgs),
    /// Choose files in the app, and open it if necessary. Used by the right-click menu
    #[command(hide = true)]
    Open { files: Vec<PathBuf> },
    /// Stays open without a window until its input ends. Only for tests
    #[command(hide = true)]
    Hold,
}

#[derive(Args)]
#[command(override_usage = "pcsend send [OPTIONS] <FILES>... <DEVICE>")]
struct SendArgs {
    /// Files or folders, then the name of the paired PC
    #[arg(required = true, num_args = 1.., value_names = ["FILES", "DEVICE"])]
    what: Vec<PathBuf>,
    /// Name of the paired PC, instead of putting it last
    #[arg(long, value_name = "DEVICE")]
    to: Option<String>,
    /// Also send files inside folders that look like secrets, such as .env
    #[arg(long)]
    include_secrets: bool,
    /// Address of the other PC, if it is not found automatically
    #[arg(long, value_name = "IP")]
    address: Option<String>,
}

#[derive(Args)]
struct TextArgs {
    /// The text, or - to read it from standard input
    #[arg(allow_hyphen_values = true)]
    text: String,
    /// Name of the paired PC
    device: String,
    /// Address of the other PC, if it is not found automatically
    #[arg(long, value_name = "IP")]
    address: Option<String>,
}

#[derive(Args)]
struct MenuArgs {
    /// Remove them again
    #[arg(long)]
    remove: bool,
}

#[derive(Args)]
struct PairArgs {
    /// The 6 digits shown on the other PC
    code: Option<String>,
    /// Address of the other PC, if it is not found automatically
    #[arg(long, value_name = "IP")]
    address: Option<String>,
    /// Which PC to pair with, if several are showing a code
    #[arg(long, value_name = "NAME")]
    with: Option<String>,
    /// Name other PCs see for this one
    #[arg(long, value_name = "NAME")]
    name: Option<String>,
    /// List connected PCs and whether they are online
    #[arg(long, conflicts_with_all = ["code", "remove"])]
    list: bool,
    /// Disconnect a PC
    #[arg(long, value_name = "DEVICE", conflicts_with = "code")]
    remove: Option<String>,
}

#[derive(Args)]
#[group(multiple = false)]
struct FirewallArgs {
    /// Remove the rule again
    #[arg(long)]
    remove: bool,
    /// Only show whether something blocks other devices
    #[arg(long)]
    status: bool,
    #[arg(long, hide = true)]
    allow_as_admin: bool,
    #[arg(long, hide = true)]
    remove_as_admin: bool,
    #[arg(long, hide = true)]
    forget_login_as_admin: bool,
}

/// JSON for programs, text for people, and an exit code.
struct Output {
    json: Value,
    text: String,
    code: i32,
}

fn output(json: Value, text: impl Into<String>) -> Result<Output> {
    Ok(Output { json, text: text.into(), code: 0 })
}

/// True if a person is looking, and not a script or an agent.
fn in_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

pub fn main() -> i32 {
    if std::env::args_os().len() == 1 && in_terminal() {
        let done = Config::open().and_then(|c| app::run(c, vec![]));
        return finish(false, done.and_then(|_| output(json!({}), "")));
    }
    let wants_json = std::env::args().any(|a| a == "--json");
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) if wants_json && e.use_stderr() => {
            let text = e.to_string();
            let line = text.lines().next().unwrap_or("").trim_start_matches("error: ");
            return finish(true, Err(Error::new(Kind::Usage, line)));
        }
        Err(e) => {
            let _ = e.print();
            return e.exit_code();
        }
    };
    let result = Config::open().and_then(|c| match cli.command {
        Cmd::Send(a) => run_send(&c, a, cli.json),
        Cmd::Text(a) => run_text(&c, a),
        Cmd::Menu(a) => run_menu(a),
        Cmd::Devices => list_devices(&c),
        Cmd::Pair(a) => run_pair(&c, a, cli.json),
        Cmd::Firewall(a) => run_firewall(a),
        Cmd::Open { files } => door::open_with(&c, files).and_then(|_| output(json!({}), "")),
        Cmd::Hold => hold(&c),
    });
    finish(cli.json, result)
}

fn finish(json: bool, result: Result<Output>) -> i32 {
    // A closed pipe is not worth a crash.
    let mut out = std::io::stdout().lock();
    match result {
        Ok(mut o) => {
            if json {
                o.json["ok"] = true.into();
                let _ = writeln!(out, "{}", o.json);
            } else if !o.text.is_empty() {
                let _ = writeln!(out, "{}", o.text.trim_end());
            }
            o.code
        }
        Err(e) => {
            if json {
                let v = json!({"ok": false, "error": e.kind, "message": e.message, "retryable": e.kind.retryable()});
                let _ = writeln!(out, "{v}");
            } else {
                eprintln!("{} {e}", paint(Paint::Bad, "error:"));
            }
            e.kind.exit_code()
        }
    }
}

/// A symbol before a line. Left out where a program may read the text.
fn dot(p: Paint, symbol: &str) -> String {
    if look::colors() { format!("{} ", paint(p, symbol)) } else { String::new() }
}

/// The open app, which does the work.
fn app(config: &Config) -> Result<std::fs::File> {
    door::knock(config)?
        .ok_or_else(|| Error::new(Kind::NotPaired, "pcsend is not open. Open it here and on the other PC, and press p to pair"))
}

fn strange() -> Error {
    Error::new(Kind::Internal, "unexpected answer from the open pcsend")
}

fn list_devices(config: &Config) -> Result<Output> {
    let Answer::Devices(devices) = door::ask(app(config)?, &Call::Devices(true), |_| {})? else { return Err(strange()) };
    let (peers, online): (Vec<Peer>, Vec<Option<String>>) = devices.into_iter().unzip();
    let list: Vec<Value> =
        peers.iter().zip(&online).map(|(p, o)| json!({"name": p.name, "id": p.id, "online": o.is_some(), "via": o})).collect();
    let longest = peers.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let line = |(p, o): (&Peer, &Option<String>)| match o {
        Some(via) => format!("{}{:longest$}  {}\n", dot(Paint::Good, ON), p.name, paint(Paint::Dim, format!("online ({via})"))),
        None => format!("{}{:longest$}  {}\n", dot(Paint::Dim, OFF), p.name, paint(Paint::Dim, "offline")),
    };
    let mut text: String = peers.iter().zip(&online).map(line).collect();
    if peers.is_empty() {
        text = "No PC is connected. Press p in pcsend on both PCs".into();
    }
    output(json!({"devices": list}), text)
}

fn run_menu(a: MenuArgs) -> Result<Output> {
    if a.remove {
        menu::remove()?;
        return output(json!({"menu": false}), "Removed from the right-click menu");
    }
    menu::add()?;
    output(
        json!({"menu": true}),
        "Added. Right-click files in Explorer and choose Send with pcsend.\nOn Windows 11 it is under Show more options.",
    )
}

/// True if every argument is a file, so the PC is still missing.
fn no_device(open: Option<std::fs::File>, what: &[PathBuf]) -> Result<bool> {
    let Some(last) = what.last().filter(|_| what.iter().all(|w| w.exists())) else { return Ok(false) };
    let Some(pipe) = open else { return Ok(true) };
    let Answer::Devices(pcs) = door::ask(pipe, &Call::Devices(false), |_| {})? else { return Err(strange()) };
    let name = last.to_string_lossy();
    Ok(!pcs.iter().any(|(p, _)| p.name.eq_ignore_ascii_case(&name) || p.id == name))
}

/// The app was started in another folder.
fn full(what: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let one = |p: &PathBuf| std::path::absolute(p).map_err(|e| Error::new(Kind::Usage, format!("cannot find {}: {e}", p.display())));
    what.iter().map(one).collect()
}

fn run_send(config: &Config, mut a: SendArgs, json: bool) -> Result<Output> {
    let started = Instant::now();
    if a.to.is_none() && !json && in_terminal() && a.address.is_none() && !a.include_secrets && no_device(door::knock(config)?, &a.what)? {
        let files = full(&a.what)?;
        match door::knock(config)? {
            Some(pipe) => drop(door::ask(pipe, &Call::Open(files), |_| {})?),
            None => app::run(config.clone(), files)?,
        }
        return output(json!({}), "");
    }
    let last = |a: &mut SendArgs| a.what.pop().unwrap_or_default().to_string_lossy().into_owned();
    let device = a.to.take().unwrap_or_else(|| last(&mut a));
    if a.what.is_empty() {
        return err(Kind::Usage, "say what to send and where, for example: pcsend send photo.jpg laptop");
    }
    let mut progress = Progress::new(!json);
    let call = Call::Send { files: full(&a.what)?, to: device, address: a.address, secrets: a.include_secrets };
    let result = door::ask(app(config)?, &call, |m| {
        if let Answer::Progress(done, total) = m {
            progress.show(done, total);
        }
    });
    progress.clear();
    let Answer::Sent(o) = result? else { return Err(strange()) };
    let seconds = started.elapsed().as_secs_f64();
    let line = |s: &send::Saved| {
        let arrow = paint(Paint::Dim, format!("-> {}{}", s.path, if s.already { " (already there)" } else { "" }));
        format!("{} {arrow}\n", s.name)
    };
    let mut text: String = o.saved.iter().map(line).collect();
    o.skipped.iter().for_each(|(p, why)| text += &format!("{} {p}: {why}\n", paint(Paint::Warn, "Skipped")));
    text += &dot(Paint::Good, DONE);
    if o.saved.iter().all(|s| s.already) {
        text += &format!("{} already has everything. Nothing was sent.\n", o.device);
    } else {
        text += &format!("Sent {} ({}) to {} over {} in {seconds:.1} s.\n", plural(o.files, "file"), size(o.bytes), o.device, o.via);
    }
    output(
        json!({
            "device": o.device, "via": o.via,
            "saved": o.saved.iter().map(|s| json!({"name": s.name, "path": s.path, "already_there": s.already})).collect::<Vec<_>>(),
            "skipped": o.skipped.iter().map(|(p, why)| json!({"path": p, "reason": why})).collect::<Vec<_>>(),
            "files": o.files, "bytes": o.bytes, "bytes_sent": o.bytes_sent, "seconds": (seconds * 1000.0).round() / 1000.0,
        }),
        text,
    )
}

fn run_text(config: &Config, a: TextArgs) -> Result<Output> {
    let mut plain = a.text;
    if plain == "-" {
        let mut data = vec![];
        let read = std::io::stdin().take(text::LONGEST as u64 + 1).read_to_end(&mut data);
        read.map_err(|e| Error::new(Kind::Source, format!("cannot read the text: {e}")))?;
        plain = String::from_utf8(data).map_err(|_| Error::new(Kind::Source, "the text is not UTF-8"))?;
        plain = plain.trim_start_matches('\u{feff}').to_string();
    }
    let text = Text::new(plain, None);
    text.check()?;
    let bytes = text.plain.len();
    let call = Call::Text { text, to: a.device, address: a.address };
    let Answer::TextSent(device, via) = door::ask(app(config)?, &call, |_| {})? else { return Err(strange()) };
    let say = format!("{}Text sent to {device}. Press c in pcsend there to copy it", dot(Paint::Good, DONE));
    output(json!({"device": device, "via": via, "bytes": bytes}), say)
}

fn run_pair(config: &Config, a: PairArgs, json: bool) -> Result<Output> {
    if a.list {
        return list_devices(config);
    }
    let peer = |m| if let Answer::Peer(p) = m { Ok(p) } else { Err(strange()) };
    if let Some(name) = a.remove {
        let gone = door::ask(app(config)?, &Call::Remove(name), |_| {}).and_then(peer)?;
        return output(json!({"removed": gone.name}), format!("{} is disconnected", gone.name));
    }
    if let Some(name) = &a.name {
        let mut s = config.settings()?;
        s.name = Some(crate::paths::clean_pc_name(name));
        config.save_settings(&s)?;
    }
    let mut waiting = Waiting { json, live: !json && look::colors() && std::io::stderr().is_terminal(), shown: u64::MAX };
    // A person can keep a window open. A script needs the app.
    let pipe = match door::knock(config)? {
        None if !json && in_terminal() => return session(config, a, waiting),
        Some(pipe) => pipe,
        None => app(config)?,
    };
    let call = match a.code {
        Some(code) => Call::Join { code, address: a.address, with: a.with },
        None => Call::Host,
    };
    let result = door::ask(pipe, &call, |m| match m {
        Answer::Code(digits) => waiting.code(&digits, None),
        Answer::Left(left) => waiting.left(left),
        _ => {}
    });
    waiting.done();
    let paired = result.and_then(peer)?;
    output(json!({"paired": paired.name, "id": paired.id}), format!("Paired with {}", paint(Paint::Good, &paired.name)))
}

/// Shows a code and the time left while nobody has used it.
struct Waiting {
    json: bool,
    live: bool,
    shown: u64,
}

impl Waiting {
    fn code(&self, digits: &str, phones: Option<&Phones>) {
        let mut out = std::io::stdout();
        let _ = if self.json {
            writeln!(out, "{}", json!({"event": "code", "code": digits, "expires_seconds": 120}))
        } else {
            let command = paint(Paint::Accent, format!("pcsend pair {digits}"));
            if let Some(p) = phones {
                let link = paint(Paint::Accent, &p.link);
                if look::colors() {
                    // Black on white in every theme, so cameras can read it.
                    let row = |l: String| format!("  \x1b[38;2;0;0;0;48;2;255;255;255m{l}\x1b[0m\n");
                    let qr: String = phone::qr(&p.link, digits).into_iter().map(row).collect();
                    let _ = writeln!(out, "\n{qr}\nOn a phone, scan this. Or open {link} and type the code.");
                } else {
                    let _ = writeln!(out, "On a phone, open {link} and type the code.");
                }
            } else {
                let _ = writeln!(out, "To connect a phone, press p in the pcsend window that is open.");
            }
            let wait = if self.live { "" } else { "\nWaiting up to 2 minutes..." };
            writeln!(out, "Code: {}\nOn the other PC, run: {command}{wait}", paint(Paint::Bold, digits))
        };
        let _ = out.flush();
    }

    fn left(&mut self, left: Duration) {
        if left.as_secs() != self.shown {
            self.shown = left.as_secs();
            if self.live {
                eprint!("\rWaiting  {}:{:02}\x1b[K", self.shown / 60, self.shown % 60);
            }
        }
    }

    fn done(&self) {
        if self.live {
            eprint!("\r\x1b[K");
        }
    }
}

/// Pairs in this window and stays connected until the person ends it.
fn session(config: &Config, a: PairArgs, mut waiting: Waiting) -> Result<Output> {
    let no_app = |_| err(Kind::Busy, "pcsend is open in a terminal, not as the app. Press Enter there first, or use `pcsend send`");
    let door = Door::open(config, std::sync::Arc::new(no_app))?;
    old::clean(config);
    let _receiver = service::Receiver::start(config)?;
    pair::leave_with_the_window(config);
    let gone = |name: &str| output(json!({"disconnected": name}), format!("{name} is disconnected"));
    if let Some(code) = &a.code {
        let peer = pair::join(config, code, a.address.as_deref(), a.with.as_deref())?;
        stay_with_pc(config, &door, &peer)?;
        return gone(&peer.name);
    }
    let (tx, phone) = std::sync::mpsc::channel();
    let phones = Phones::start(config, move |name| drop(tx.send(name.to_string()))).ok();
    let code = std::sync::Arc::new(pair::Code::new());
    if let Some(p) = &phones {
        p.set_code(Some(code.clone()));
    }
    let (mut connected, mut announced) = (None, false);
    let result = pair::host(config, &code, |left| {
        // The first call comes when it is ready.
        if !std::mem::replace(&mut announced, true) {
            waiting.code(&code.digits, phones.as_ref());
        }
        waiting.left(left);
        connected = connected.take().or_else(|| phone.try_recv().ok());
        connected.is_none()
    });
    waiting.done();
    // The code is used up a moment before the phone is announced.
    let connected = connected.or_else(|| result.is_err().then(|| phone.recv_timeout(Duration::from_millis(200)).ok())?);
    if let (Some(name), Some(phones)) = (connected, &phones) {
        stay(config, phones, &name, waiting.live)?;
        return gone(&name);
    }
    let peer = result?;
    // Only one device in this window.
    drop(phones);
    stay_with_pc(config, &door, &peer)?;
    gone(&peer.name)
}

fn failed(e: std::io::Error) -> Error {
    Error::new(Kind::Internal, e.to_string())
}

/// Keys from before belong to nothing.
fn forget_keys() -> Result<()> {
    use ratatui::crossterm::event::{poll, read};
    while poll(Duration::ZERO).map_err(failed)? {
        read().map_err(failed)?;
    }
    Ok(())
}

/// True if the person pressed Enter during a short wait. Also says when text arrives, and copies it.
fn pressed_enter(config: &Config, seen: &mut u64) -> Result<bool> {
    use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, poll, read};
    let texts = config.texts();
    if let Some(new) = texts.first().filter(|t| t.id > *seen) {
        *seen = new.id;
        println!("{}Text from {}. Press c to copy it", dot(Paint::Good, DONE), new.from);
    }
    if !poll(Duration::from_millis(300)).map_err(failed)? {
        return Ok(false);
    }
    let Event::Key(k) = read().map_err(failed)? else { return Ok(false) };
    if k.kind == KeyEventKind::Press
        && k.code == KeyCode::Char('c')
        && let Some(new) = texts.first()
    {
        match clip::write(&new.text) {
            Ok(()) => println!("Copied. Paste it anywhere"),
            Err(e) => println!("{e}"),
        }
    }
    Ok(k.kind == KeyEventKind::Press && matches!(k.code, KeyCode::Enter | KeyCode::Esc))
}

/// Receives from a PC, and lets commands in other windows send to it, until either side ends it.
fn stay_with_pc(config: &Config, door: &Door, peer: &Peer) -> Result<()> {
    forget_keys()?;
    let inbox = config.inbox()?;
    println!("{}{} is connected", dot(Paint::Good, ON), paint(Paint::Bold, &peer.name));
    println!("Its files arrive in {}", inbox.display());
    println!("To send, open another window and run: {}", paint(Paint::Accent, format!("pcsend send <file> {}", peer.name)));
    println!("Keep this open. Press Enter to disconnect");
    let mut known = send::arrived(config, &inbox);
    let (mut sure, mut seen) = (false, 0);
    loop {
        let enter = pressed_enter(config, &mut seen)?;
        let now = send::arrived(config, &inbox);
        for (name, ..) in now.iter().filter(|n| known.iter().all(|k| (&k.0, k.1) != (&n.0, n.1))) {
            println!("{}{name} arrived", dot(Paint::Good, DONE));
        }
        known = now;
        if !config.peers().iter().any(|p| p.id == peer.id) {
            return Ok(());
        }
        let unfinished = staging::arriving(&config.home) || door.working();
        sure &= unfinished;
        if enter && unfinished && !std::mem::replace(&mut sure, true) {
            println!("Something is not finished. Press Enter again to disconnect anyway");
        } else if enter {
            pair::leave(config);
            return Ok(());
        }
    }
}

/// Keeps a phone connected until the person presses Enter.
fn stay(config: &Config, phones: &Phones, name: &str, live: bool) -> Result<()> {
    forget_keys()?;
    println!("{}{} is connected", dot(Paint::Good, ON), paint(Paint::Bold, name));
    println!("Its files arrive in {}", config.inbox()?.display());
    println!("Keep this open. Press Enter to disconnect");
    let (mut arrived, mut line, mut seen) = (0, String::new(), 0);
    loop {
        let view = phones.list().into_iter().find(|p| p.name == name);
        let count = view.as_ref().map_or(0, |v| v.arrived);
        let now = view.and_then(|v| v.now).map_or(String::new(), |(file, percent, speed)| {
            format!("{file}  {percent}%{}", speed.map(|s| format!("  {}/s", size(s))).unwrap_or_default())
        });
        if live && (count != arrived || now != line) {
            eprint!("\r\x1b[K");
        }
        if count != arrived {
            println!("{}{} arrived", dot(Paint::Good, DONE), plural(count, "file"));
        } else if live && now != line {
            eprint!("{}", now.chars().take(70).collect::<String>());
        }
        (arrived, line) = (count, now);
        if pressed_enter(config, &mut seen)? {
            if live {
                eprint!("\r\x1b[K");
            }
            return Ok(());
        }
    }
}

fn run_firewall(a: FirewallArgs) -> Result<Output> {
    if a.allow_as_admin {
        service::allow_as_admin()?;
    } else if a.remove_as_admin {
        service::disallow_as_admin()?;
    } else if a.forget_login_as_admin {
        service::forget_login_as_admin()?;
    } else if a.remove {
        service::disallow()?;
    } else if !a.status {
        service::allow()?;
    }
    if a.allow_as_admin || a.remove_as_admin || a.forget_login_as_admin {
        return output(json!({}), "");
    }
    let (allowed, public) = (service::allowed(), service::public_network());
    let mut text =
        if allowed { "Allowed in Windows Firewall\n" } else { "Not allowed in Windows Firewall. Run `pcsend firewall`\n" }.to_string();
    if let Some(p) = &public {
        text += &format!("{} {p}\n", paint(Paint::Warn, "warning:"));
    }
    output(json!({"allowed": allowed, "warning": public}), text)
}

/// The app without a window.
fn hold(config: &Config) -> Result<Output> {
    if !net::local_only() {
        return err(Kind::Usage, "this is only for tests");
    }
    let show = |files: Vec<PathBuf>| {
        println!("{}", json!({"files": files}));
        Ok(())
    };
    let _door = Door::open(config, std::sync::Arc::new(show))?;
    let _receiver = service::Receiver::start(config)?;
    old::clean(config);
    println!("{}", json!({"ready": true}));
    let texts = config.clone();
    std::thread::spawn(move || {
        let mut seen = 0;
        loop {
            for t in texts.texts().iter().rev().filter(|t| t.id > seen) {
                println!("{}", json!({"text": t.text.plain, "html": t.text.html, "from": t.from}));
            }
            seen = texts.texts().first().map_or(0, |t| t.id);
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let _ = std::io::stdin().read_line(&mut String::new());
    pair::leave(config);
    output(json!({}), "")
}
