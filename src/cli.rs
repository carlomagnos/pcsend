//! Commands, output and exit codes.

use crate::config::{Config, Peer};
use crate::door::{self, Answer, Call, Door};
use crate::error::{Error, Kind, Result, err};
use crate::look::{self, DONE, OFF, ON, Paint, Progress, paint, plural, size};
use crate::phone::{self, Phones};
use crate::{app, menu, net, pair, send, service, staging};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::io::{IsTerminal, Write};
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
    /// Send files or folders to a paired PC's inbox
    Send(SendArgs),
    /// List paired PCs and whether they are online
    Devices,
    /// Add paired PCs to the Send to menu in Explorer
    Menu(MenuArgs),
    /// Connect a phone or PC: run without a code on one, then with its code on the other
    Pair(PairArgs),
    /// Receive files in the background
    Receive(ReceiveArgs),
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
    /// Keep the window open long enough to read it. Used by the Send to menu
    #[arg(long, hide = true, conflicts_with = "json")]
    window: bool,
    /// Also send files inside folders that look like secrets, such as .env
    #[arg(long)]
    include_secrets: bool,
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
    /// List paired PCs and whether they are online
    #[arg(long, conflicts_with_all = ["code", "remove"])]
    list: bool,
    /// Stop trusting a PC
    #[arg(long, value_name = "DEVICE", conflicts_with = "code")]
    remove: Option<String>,
}

#[derive(Args)]
struct ReceiveArgs {
    /// Folder for files that others send. Normally Downloads
    #[arg(long, value_name = "FOLDER")]
    inbox: Option<PathBuf>,
    /// Port to listen on
    #[arg(long)]
    port: Option<u16>,
    /// Show whether it is running, and any setup problems
    #[arg(long, group = "mode")]
    status: bool,
    /// Stop receiving
    #[arg(long, group = "mode")]
    stop: bool,
    /// Allow it in the firewall and start it at login. Windows asks for admin approval
    #[arg(long, group = "mode")]
    install: bool,
    /// Undo --install
    #[arg(long, group = "mode")]
    uninstall: bool,
    /// Run in this window instead of the background
    #[arg(long, group = "mode")]
    foreground: bool,
    #[arg(long, hide = true, group = "mode", requires = "user")]
    install_as_admin: bool,
    #[arg(long, hide = true, group = "mode")]
    uninstall_as_admin: bool,
    #[arg(long, hide = true)]
    user: Option<String>,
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
    let window = matches!(&cli.command, Cmd::Send(a) if a.window);
    let result = Config::open().and_then(|c| match cli.command {
        Cmd::Send(a) => run_send(&c, a, cli.json),
        Cmd::Menu(a) => run_menu(&c, a),
        Cmd::Devices => list_devices(&c),
        Cmd::Pair(a) => run_pair(&c, a, cli.json),
        Cmd::Receive(a) => run_receive(&c, a),
    });
    let failed = result.is_err();
    let code = finish(cli.json, result);
    if window && failed {
        eprintln!("Press Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    } else if window {
        std::thread::sleep(Duration::from_secs(3));
    }
    code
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

fn strange() -> Error {
    Error::new(Kind::Internal, "unexpected answer from the open pcsend")
}

fn list_devices(config: &Config) -> Result<Output> {
    let devices = match door::knock(config)? {
        Some(pipe) => match door::ask(pipe, &Call::Devices, |_| {})? {
            Answer::Devices(d) => d,
            _ => return Err(strange()),
        },
        None => net::devices(config)?,
    };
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
        text = "No paired PCs yet. Run `pcsend pair`".into();
    }
    output(json!({"devices": list}), text)
}

fn run_menu(config: &Config, a: MenuArgs) -> Result<Output> {
    if a.remove {
        let folder = menu::remove()?;
        return output(json!({"devices": [], "folder": folder}), "Removed from the Send to menu");
    }
    let (names, folder) = menu::add(config)?;
    let text = format!(
        "Added {} to the Send to menu. Right-click files in Explorer to use it.\nRun this again after pairing another PC.",
        names.join(", ")
    );
    output(json!({"devices": names, "folder": folder}), text)
}

/// True if every argument is a file, so the PC is still missing.
fn no_device(config: &Config, what: &[PathBuf]) -> Result<bool> {
    let Some(last) = what.last() else { return Ok(false) };
    let name = last.to_string_lossy();
    let paired = config.peers()?.iter().any(|p| p.name.eq_ignore_ascii_case(&name) || p.id == name);
    Ok(!paired && what.iter().all(|w| w.exists()))
}

fn run_send(config: &Config, mut a: SendArgs, json: bool) -> Result<Output> {
    let started = Instant::now();
    if a.to.is_none() && !json && in_terminal() && a.address.is_none() && !a.include_secrets && no_device(config, &a.what)? {
        app::run(config.clone(), a.what)?;
        return output(json!({}), "");
    }
    let last = |a: &mut SendArgs| a.what.pop().unwrap_or_default().to_string_lossy().into_owned();
    let device = a.to.take().unwrap_or_else(|| last(&mut a));
    if a.what.is_empty() {
        return err(Kind::Usage, "say what to send and where, for example: pcsend send photo.jpg laptop");
    }
    let mut progress = Progress::new(!json);
    let result = match door::knock(config)? {
        Some(pipe) => {
            // The app was started in another folder.
            let full =
                |p: &PathBuf| std::path::absolute(p).map_err(|e| Error::new(Kind::Usage, format!("cannot find {}: {e}", p.display())));
            let files = a.what.iter().map(full).collect::<Result<_>>()?;
            let call = Call::Send { files, to: device, address: a.address, secrets: a.include_secrets };
            door::ask(pipe, &call, |m| {
                if let Answer::Progress(done, total) = m {
                    progress.show(done, total);
                }
            })
            .and_then(|m| if let Answer::Sent(o) = m { Ok(o) } else { Err(strange()) })
        }
        None => send::send(config, &a.what, &device, a.address.as_deref(), a.include_secrets, &mut |done, total| {
            progress.show(done, total);
            Ok(())
        }),
    };
    progress.clear();
    let o = result?;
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

fn run_pair(config: &Config, a: PairArgs, json: bool) -> Result<Output> {
    if a.list {
        return list_devices(config);
    }
    let peer = |m| if let Answer::Peer(p) = m { Ok(p) } else { Err(strange()) };
    if let Some(name) = a.remove {
        let gone = match door::knock(config)? {
            Some(pipe) => door::ask(pipe, &Call::Remove(name), |_| {}).and_then(peer)?,
            None => {
                let found = config.find_peer(&name)?;
                config.remove_peer(&found.id)?;
                found
            }
        };
        return output(json!({"removed": gone.name}), format!("{} can no longer send to this PC", gone.name));
    }
    if let Some(name) = &a.name {
        let mut s = config.settings()?;
        s.name = Some(crate::paths::clean_pc_name(name));
        config.save_settings(&s)?;
    }
    let mut waiting = Waiting { json, live: !json && look::colors() && std::io::stderr().is_terminal(), shown: u64::MAX };
    let paired = if let Some(pipe) = door::knock(config)? {
        // The open app keeps the connection.
        let call = match a.code {
            Some(code) => Call::Join { code, address: a.address, with: a.with },
            None => Call::Host,
        };
        let result = door::ask(pipe, &call, |m| match m {
            Answer::Code(digits) => waiting.code(&digits, None, true),
            Answer::Left(left) => waiting.left(left),
            _ => {}
        });
        waiting.done();
        result.and_then(peer)?
    } else if !json && in_terminal() {
        return session(config, a, waiting);
    } else if let Some(code) = a.code {
        pair::join(config, &code, a.address.as_deref(), a.with.as_deref())?
    } else {
        let code = pair::Code::new().into();
        pair::host(config, &code, |left| {
            // The first call comes when it is ready.
            if waiting.shown == u64::MAX {
                waiting.code(&code.digits, None, false);
            }
            waiting.left(left);
            true
        })?
    };
    output(json!({"paired": paired.name, "id": paired.id}), format!("Paired with {}", paint(Paint::Good, &paired.name)))
}

/// Shows a code and the time left while nobody has used it.
struct Waiting {
    json: bool,
    live: bool,
    shown: u64,
}

impl Waiting {
    fn code(&self, digits: &str, phones: Option<&Phones>, app_open: bool) {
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
            } else if app_open {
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
    let config = &config.temporary()?;
    let door = Door::open(config)?;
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
            waiting.code(&code.digits, phones.as_ref(), false);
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

/// True if the person pressed Enter during a short wait.
fn pressed_enter() -> Result<bool> {
    use ratatui::crossterm::event::{Event, KeyCode, KeyEventKind, poll, read};
    Ok(poll(Duration::from_millis(300)).map_err(failed)?
        && matches!(read().map_err(failed)?, Event::Key(k) if k.kind == KeyEventKind::Press && matches!(k.code, KeyCode::Enter | KeyCode::Esc)))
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
    let mut sure = false;
    loop {
        let enter = pressed_enter()?;
        let now = send::arrived(config, &inbox);
        for (name, ..) in now.iter().filter(|n| known.iter().all(|k| (&k.0, k.1) != (&n.0, n.1))) {
            println!("{}{name} arrived", dot(Paint::Good, DONE));
        }
        known = now;
        if !config.peers()?.iter().any(|p| p.id == peer.id) {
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
    let (mut arrived, mut line) = (0, String::new());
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
        if pressed_enter()? {
            if live {
                eprint!("\r\x1b[K");
            }
            return Ok(());
        }
    }
}

fn run_receive(config: &Config, a: ReceiveArgs) -> Result<Output> {
    if a.install_as_admin {
        service::install_as_admin(&a.user.unwrap_or_default())?;
        return output(json!({}), "");
    }
    if a.uninstall_as_admin {
        service::uninstall_as_admin()?;
        return output(json!({}), "");
    }
    let mut settings = config.settings()?;
    if a.inbox.is_some() || a.port.is_some() {
        if let Some(inbox) = &a.inbox {
            let full = std::path::absolute(inbox).map_err(|e| Error::new(Kind::Usage, e.to_string()))?;
            std::fs::create_dir_all(&full).map_err(|e| Error::new(Kind::Usage, format!("cannot use {}: {e}", full.display())))?;
            settings.inbox = Some(service::check_folder(&full)?);
        }
        let new_port = a.port.is_some_and(|p| p != config.port().unwrap_or(0));
        if new_port && service::running(config)?.is_some() {
            return err(Kind::Usage, "stop the receiver before changing its port");
        }
        settings.port = a.port.or(settings.port);
        config.save_settings(&settings)?;
    }
    if a.stop {
        let was = service::stop(config)?;
        return output(json!({"running": false, "was_running": was}), if was { "Stopped" } else { "It was not running" });
    }
    if a.uninstall {
        service::uninstall()?;
        return output(json!({"installed": false}), "Removed the firewall rule and start at login");
    }
    if a.foreground {
        service::serve(config)?;
        return output(json!({"running": false}), "Stopped");
    }
    if a.install {
        service::install()?;
    }
    let mut running = service::running(config)?;
    let already = running.is_some();
    if !a.status && !already {
        running = Some(service::start(config)?);
    }
    let warnings = service::warnings();
    let inbox = config.inbox()?.display().to_string();
    let login = service::starts_at_login();
    let mut text = match &running {
        Some(r) => format!(
            "{}Receiving on port {}{}\nFiles arrive in {inbox}\n",
            dot(Paint::Good, ON),
            r.port,
            if already { " (already running)" } else { "" }
        ),
        None => format!("{}Not receiving\n", dot(Paint::Warn, OFF)),
    };
    text += if login { "Starts at login\n" } else { "Does not start at login\n" };
    warnings.iter().for_each(|w| text += &format!("{} {w}\n", paint(Paint::Warn, "warning:")));
    output(
        json!({
            "running": running.is_some(), "already_running": already, "inbox": inbox,
            "port": running.as_ref().map(|r| r.port), "starts_at_login": login,
            "name": config.name()?, "warnings": warnings,
        }),
        text,
    )
}
