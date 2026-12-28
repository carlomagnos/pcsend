//! Commands, output and exit codes.

use crate::config::{Config, Peer};
use crate::error::{Error, Kind, Result, err};
use crate::{menu, net, pair, send, service};
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::io::Write;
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

#[derive(Parser)]
#[command(version, about, after_help = EXIT_CODES)]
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
    /// Pair two PCs once: run without a code on one, then with its code on the other
    Pair(PairArgs),
    /// Receive files in the background
    Receive(ReceiveArgs),
}

#[derive(Args)]
#[command(override_usage = "agentsend send [OPTIONS] <FILES>... <DEVICE>")]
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
    /// Folder for files that others send. Normally Downloads\\agentsend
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

pub fn main() -> i32 {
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
                eprintln!("error: {e}");
            }
            e.kind.exit_code()
        }
    }
}

fn list_devices(config: &Config) -> Result<Output> {
    let id = config.identity()?;
    let peers = config.peers()?;
    let online: Vec<Option<&str>> = std::thread::scope(|s| {
        let jobs: Vec<_> = peers.iter().map(|p| s.spawn(|| net::dial(config, &id, p, None).ok().map(|(_, via)| via))).collect();
        jobs.into_iter().map(|j| j.join().unwrap_or(None)).collect()
    });
    let list: Vec<Value> =
        peers.iter().zip(&online).map(|(p, o)| json!({"name": p.name, "id": p.id, "online": o.is_some(), "via": o})).collect();
    let mut text: String = peers
        .iter()
        .zip(&online)
        .map(|(p, o)| format!("{}  {}\n", p.name, o.map_or("offline".into(), |v| format!("online ({v})"))))
        .collect();
    if peers.is_empty() {
        text = "No paired PCs yet. Run `agentsend pair`".into();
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

fn size(bytes: u64) -> String {
    match bytes {
        0..1_000_000 => format!("{:.0} KB", (bytes as f64 / 1e3).ceil()),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

/// Shows progress on one line, in a terminal only.
struct Progress {
    start: Instant,
    last: Option<Instant>,
    on: bool,
}

impl Progress {
    fn show(&mut self, done: u64, total: u64) {
        let slow = self.start.elapsed() > Duration::from_millis(500);
        if !self.on || !slow || self.last.is_some_and(|l| l.elapsed() < Duration::from_millis(200)) {
            return;
        }
        self.last = Some(Instant::now());
        let speed = done as f64 / self.start.elapsed().as_secs_f64();
        let percent = (done * 100).checked_div(total).unwrap_or(100);
        eprint!("\r{percent:3}%  {} of {}, {}/s        ", size(done), size(total), size(speed as u64));
    }

    fn clear(&self) {
        if self.last.is_some() {
            eprint!("\r{:60}\r", "");
        }
    }
}

fn run_send(config: &Config, mut a: SendArgs, json: bool) -> Result<Output> {
    use std::io::IsTerminal;
    let started = Instant::now();
    let last = |a: &mut SendArgs| a.what.pop().unwrap_or_default().to_string_lossy().into_owned();
    let device = a.to.take().unwrap_or_else(|| last(&mut a));
    if a.what.is_empty() {
        return err(Kind::Usage, "say what to send and where, for example: agentsend send photo.jpg laptop");
    }
    let mut progress = Progress { start: started, last: None, on: !json && std::io::stderr().is_terminal() };
    let result =
        send::send(config, &a.what, &device, a.address.as_deref(), a.include_secrets, &mut |done, total| progress.show(done, total));
    progress.clear();
    let o = result?;
    let seconds = started.elapsed().as_secs_f64();
    let mut text: String =
        o.saved.iter().map(|s| format!("{} -> {}{}\n", s.name, s.path, if s.already { " (already there)" } else { "" })).collect();
    o.skipped.iter().for_each(|(p, why)| text += &format!("Skipped {p}: {why}\n"));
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
    if let Some(name) = a.remove {
        let peer = config.find_peer(&name)?;
        let rest: Vec<Peer> = config.peers()?.into_iter().filter(|p| p.id != peer.id).collect();
        config.save_peers(&rest)?;
        return output(json!({"removed": peer.name}), format!("{} can no longer send to this PC", peer.name));
    }
    if let Some(name) = a.name {
        let mut s = config.settings()?;
        s.name = Some(crate::paths::clean_pc_name(&name));
        config.save_settings(&s)?;
    }
    let peer = match a.code {
        Some(code) => pair::join(config, &code, a.address.as_deref(), a.with.as_deref())?,
        None => pair::host(config, |code| {
            let mut out = std::io::stdout();
            let _ = if json {
                writeln!(out, "{}", json!({"event": "code", "code": code, "expires_seconds": 120}))
            } else {
                writeln!(out, "Code: {code}\nOn the other PC, run: agentsend pair {code}\nWaiting up to 2 minutes...")
            };
            let _ = out.flush();
        })?,
    };
    output(json!({"paired": peer.name, "id": peer.id}), format!("Paired with {}", peer.name))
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
        Some(r) => format!("Receiving on port {}{}\nFiles arrive in {inbox}\n", r.port, if already { " (already running)" } else { "" },),
        None => "Not receiving\n".to_string(),
    };
    text += if login { "Starts at login\n" } else { "Does not start at login\n" };
    warnings.iter().for_each(|w| text += &format!("warning: {w}\n"));
    output(
        json!({
            "running": running.is_some(), "already_running": already, "inbox": inbox,
            "port": running.as_ref().map(|r| r.port), "starts_at_login": login,
            "name": config.name()?, "warnings": warnings,
        }),
        text,
    )
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}
