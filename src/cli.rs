//! Commands, output and exit codes.

use crate::client::{self, Options, Outcome};
use crate::config::{Config, Peer};
use crate::error::{EXIT_NEEDS_ATTENTION, Error, Kind, Result, err};
use crate::folder::Folder;
use crate::proto::{AtRisk, Conflict, Report};
use crate::watch::{self, Watcher};
use crate::{apply, handoff, menu, net, pair, send, service};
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
  6  the other disk is full    20  synced, but something needs merging";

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
    /// Sync the current folder to a paired PC
    Sync(SyncArgs),
    /// List paired PCs and whether they are online
    Devices,
    /// Add paired PCs to the Send to menu in Explorer
    Menu(MenuArgs),
    /// Pair two PCs once: run without a code on one, then with its code on the other
    Pair(PairArgs),
    /// Receive files and syncs in the background
    Receive(ReceiveArgs),
    /// Write a summary to HANDOFF.md, then sync, so work can continue on the other PC
    Handoff(HandoffArgs),
    /// Bring back what a sync replaced or deleted. Run it on the PC that was changed
    Restore(RestoreArgs),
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
    /// Folder that holds your synced projects. Needed before others can sync to this PC
    #[arg(long, value_name = "FOLDER")]
    root: Option<PathBuf>,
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

#[derive(Args)]
struct SyncArgs {
    /// Name of the paired PC
    device: String,
    /// Folder to sync instead of the current one
    #[arg(long, value_name = "FOLDER")]
    path: Option<PathBuf>,
    /// Make the other folder an exact mirror. Everything it replaces or deletes is backed up
    #[arg(long)]
    overwrite: bool,
    /// Show what would happen without changing anything
    #[arg(long)]
    dry_run: bool,
    /// Keep running, and sync shortly after every change
    #[arg(long, conflicts_with_all = ["overwrite", "dry_run"])]
    watch: bool,
    /// Address of the other PC, if it is not found automatically
    #[arg(long, value_name = "IP")]
    address: Option<String>,
    /// List every file instead of the first 100 of each kind
    #[arg(long)]
    full: bool,
}

#[derive(Args)]
struct HandoffArgs {
    /// Name of the paired PC
    device: String,
    /// What to do next, or anything the next person or agent should know
    #[arg(long, value_name = "TEXT")]
    note: Option<String>,
    /// Read the note from a file, or from standard input with -
    #[arg(long, value_name = "FILE", conflicts_with = "note")]
    note_file: Option<PathBuf>,
    /// Folder to hand off instead of the current one
    #[arg(long, value_name = "FOLDER")]
    path: Option<PathBuf>,
    /// Show the summary and what would be synced, without changing anything
    #[arg(long)]
    dry_run: bool,
    /// Address of the other PC, if it is not found automatically
    #[arg(long, value_name = "IP")]
    address: Option<String>,
    /// List every file instead of the first 100 of each kind
    #[arg(long)]
    full: bool,
}

#[derive(Args)]
struct RestoreArgs {
    /// Backup to restore. Leave out to list them
    id: Option<String>,
    /// Synced folder, if it is not the current one
    #[arg(long, value_name = "FOLDER")]
    path: Option<PathBuf>,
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
        Cmd::Sync(a) if a.watch => run_watch(&c, a, cli.json),
        Cmd::Sync(a) => run_sync(&c, &a),
        Cmd::Handoff(a) => run_handoff(&c, a),
        Cmd::Restore(a) => run_restore(&c, a),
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
        return output(json!({"removed": peer.name}), format!("{} can no longer sync with this PC", peer.name));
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
    if a.root.is_some() || a.inbox.is_some() || a.port.is_some() {
        if let Some(root) = &a.root {
            settings.root = Some(service::check_root(root)?);
        }
        if let Some(inbox) = &a.inbox {
            let full = std::path::absolute(inbox).map_err(|e| Error::new(Kind::Usage, e.to_string()))?;
            std::fs::create_dir_all(&full).map_err(|e| Error::new(Kind::Usage, format!("cannot use {}: {e}", full.display())))?;
            settings.inbox = Some(service::check_root(&full)?);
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
    let root = settings.root.map(|r| r.display().to_string());
    let inbox = config.inbox()?.display().to_string();
    let login = service::starts_at_login();
    let mut text = match &running {
        Some(r) => format!(
            "Receiving on port {}{}\nFiles arrive in {inbox}\n{}\n",
            r.port,
            if already { " (already running)" } else { "" },
            match &root {
                Some(r) => format!("Synced projects are in {r}"),
                None => "Syncing to this PC is off. To allow it, choose a folder with --root".into(),
            }
        ),
        None => "Not receiving\n".to_string(),
    };
    text += if login { "Starts at login\n" } else { "Does not start at login\n" };
    warnings.iter().for_each(|w| text += &format!("warning: {w}\n"));
    output(
        json!({
            "running": running.is_some(), "already_running": already, "root": root, "inbox": inbox,
            "port": running.as_ref().map(|r| r.port), "starts_at_login": login,
            "name": config.name()?, "warnings": warnings,
        }),
        text,
    )
}

fn plural(n: usize, one: &str) -> String {
    match (n, one.strip_suffix('y')) {
        (1, _) => format!("1 {one}"),
        (_, Some(stem)) if one == "copy" => format!("{n} {stem}ies"),
        _ => format!("{n} {one}{}", if one.ends_with("ch") || one.ends_with("sh") { "es" } else { "s" }),
    }
}

fn risk_text(r: &AtRisk, limit: usize) -> String {
    let mut t = String::new();
    let mut section = |title: String, lines: Vec<String>| {
        if !lines.is_empty() {
            t += &format!("  {title}\n");
            lines.iter().take(limit).for_each(|l| t += &format!("    {l}\n"));
            if lines.len() > limit {
                t += &format!("    ...and {} more\n", lines.len() - limit);
            }
        }
    };
    section(plural(r.commits.len(), "commit"), r.commits.iter().map(|c| format!("{} {} ({})", c.id, c.subject, c.branch)).collect());
    section(plural(r.branches.len(), "branch"), r.branches.clone());
    section(plural(r.stashes.len(), "stash"), r.stashes.clone());
    section(plural(r.uncommitted.len(), "uncommitted change"), r.uncommitted.iter().map(|f| format!("{} ({})", f.path, f.state)).collect());
    t
}

fn run_sync(config: &Config, a: &SyncArgs) -> Result<Output> {
    let started = Instant::now();
    let limit = if a.full { usize::MAX } else { 100 };
    let opts =
        Options { path: a.path.clone(), device: a.device.clone(), address: a.address.clone(), overwrite: a.overwrite, dry_run: a.dry_run };
    let mut warned = AtRisk::default();
    let outcome = client::sync(config, &opts, |plan| {
        warned = plan.at_risk.clone();
        if !plan.at_risk.is_empty() && !opts.dry_run {
            eprintln!(
                "warning: {} has work that is not on this PC. It is backed up before being replaced:\n{}",
                opts.device,
                risk_text(&plan.at_risk, 20)
            );
        }
    })?;
    let attention = needs_attention(&outcome.report);
    let mut out = describe(&outcome, &opts, limit, started.elapsed().as_secs_f64())?;
    out.json["needs_attention"] = attention.into();
    if attention && !opts.dry_run {
        out.code = EXIT_NEEDS_ATTENTION;
    }
    Ok(out)
}

/// Prints a result now instead of at the end.
fn report(json: bool, result: Result<Output>) {
    let _ = finish(json, result);
    let _ = std::io::stdout().flush();
}

/// Syncs, waits for a change, and starts over. Ends only if it cannot work.
fn run_watch(config: &Config, a: SyncArgs, json: bool) -> Result<Output> {
    const FIRST_WAIT: Duration = Duration::from_secs(2);
    const LONGEST_WAIT: Duration = Duration::from_secs(60);
    let folder = Folder::source(a.path.as_deref())?;
    let git = folder.git(&config.home)?;
    // Created first, so a change during the sync is not missed.
    let watcher = Watcher::new(&folder.path)?;
    let (mut wait, mut last_error, mut first) = (FIRST_WAIT, String::new(), true);
    loop {
        let seen = watch::seen(&folder, &git).ok();
        match run_sync(config, &a) {
            Ok(o) => {
                // Later syncs that changed nothing are not worth a line.
                if first || o.json["changed_anything"] == true || !last_error.is_empty() {
                    report(json, Ok(o));
                }
                if first && !json {
                    println!("Watching {} for changes. Press Ctrl+C to stop.", folder.path.display());
                }
                (wait, first) = (FIRST_WAIT, false);
                last_error.clear();
                loop {
                    watcher.changed(Duration::MAX);
                    // Without a clear answer, a sync finds out.
                    let now = watch::seen(&folder, &git).ok();
                    if now.is_none() || now != seen {
                        break;
                    }
                }
            }
            Err(e) if e.kind.retryable() || e.kind == Kind::Source || (e.kind == Kind::DiskFull && !first) => {
                // The same problem is reported once, not on every try.
                if e.message != last_error {
                    last_error.clone_from(&e.message);
                    report(json, Err(e));
                    if !json {
                        eprintln!("Trying again until it works.");
                    }
                }
                watcher.changed(wait);
                wait = (wait * 2).min(LONGEST_WAIT);
            }
            Err(e) => return Err(e),
        }
    }
}

fn run_handoff(config: &Config, a: HandoffArgs) -> Result<Output> {
    let note = match &a.note_file {
        Some(f) => {
            let text = if f.as_os_str() == "-" { std::io::read_to_string(std::io::stdin()) } else { std::fs::read_to_string(f) };
            Some(text.map_err(|e| Error::new(Kind::Usage, format!("cannot read the note: {e}")))?)
        }
        None => a.note,
    };
    let folder = Folder::source(a.path.as_deref())?;
    config.find_peer(&a.device)?;
    let git = folder.git(&config.home)?;
    if folder.repo {
        git.check_supported(Kind::Source)?;
    }
    let update = handoff::prepare(&folder, &git, &config.name()?, note.as_deref())?;
    if !a.dry_run {
        update.write()?;
    }
    let sync =
        SyncArgs { device: a.device, path: a.path, overwrite: false, dry_run: a.dry_run, watch: false, address: a.address, full: a.full };
    let mut out = run_sync(config, &sync).inspect_err(|e| {
        // After these errors the other PC may already have the new version.
        let unsure = matches!(e.kind, Kind::Interrupted | Kind::Checksum | Kind::Internal);
        if !a.dry_run && !unsure {
            update.undo();
        }
    })?;
    out.json["mode"] = "handoff".into();
    out.json["handoff"] = json!({"file": handoff::FILE, "changed": update.changed(), "content": update.new});
    out.text = match (a.dry_run, update.changed()) {
        (true, true) => format!("{} would become:\n\n{}\n{}", handoff::FILE, update.new.trim_end(), out.text),
        (_, true) => format!("Updated {}.\n{}", handoff::FILE, out.text),
        (_, false) => format!("{} was already up to date.\n{}", handoff::FILE, out.text),
    };
    Ok(out)
}

fn needs_attention(r: &Report) -> bool {
    !r.conflicts.is_empty()
        || !r.files_held_back.is_empty()
        || !r.blocked.is_empty()
        || r.git.as_ref().is_some_and(|g| !g.diverged.is_empty())
}

fn describe(o: &Outcome, opts: &Options, limit: usize, seconds: f64) -> Result<Output> {
    let r = &o.report;
    let cut = |list: &[String]| -> Vec<String> { list.iter().take(limit).cloned().collect() };
    let pairs =
        |list: &[Conflict], a: &str, b: &str| -> Vec<Value> { list.iter().take(limit).map(|c| json!({a: c.path, b: c.copy})).collect() };
    let reasons =
        |list: &[(String, String)]| -> Vec<Value> { list.iter().take(limit).map(|(p, why)| json!({"path": p, "reason": why})).collect() };
    let git = r.git.as_ref().map(|g| {
        json!({
            "head": g.head, "branches_added": cut(&g.added), "branches_updated": cut(&g.updated),
            "branches_removed": cut(&g.removed), "newer_there": cut(&g.newer_there),
            "diverged": pairs(&g.diverged, "branch", "saved_as"), "different_tags": cut(&g.different_tags),
            "stashes_added": g.stashes_added, "stashes_removed": g.stashes_removed, "their_staged_changes_kept": g.staged_kept,
        })
    });
    let risk = opts.overwrite.then(|| {
        let k = &r.at_risk;
        json!({
            "any": !k.is_empty(),
            "commits": k.commits.iter().take(limit).map(|c| json!({"id": c.id, "subject": c.subject, "branch": c.branch})).collect::<Vec<_>>(),
            "commit_count": k.commits.len(),
            "branches": cut(&k.branches), "stashes": cut(&k.stashes),
            "uncommitted": k.uncommitted.iter().take(limit).map(|f| json!({"path": f.path, "state": f.state})).collect::<Vec<_>>(),
            "uncommitted_count": k.uncommitted.len(),
        })
    });
    let lists = [&r.added, &r.changed, &r.deleted, &r.changed_there, &r.only_there, &r.deleted_there, &r.files_held_back];
    let truncated = lists.iter().any(|l| l.len() > limit)
        || r.conflicts.len() > limit
        || r.renamed.len() > limit
        || r.at_risk.commits.len() > limit
        || r.at_risk.uncommitted.len() > limit;
    let restore = r.backup_id.as_ref().map(|id| format!("agentsend restore {id} --path \"{}\"", r.path));
    let json = json!({
        "mode": if opts.overwrite { "overwrite" } else { "sync" },
        "dry_run": opts.dry_run, "device": o.device, "via": o.via,
        "from": o.folder.display().to_string(), "to": r.path, "created": r.created,
        "counts": {
            "added": r.added.len(), "changed": r.changed.len(), "deleted": r.deleted.len(),
            "conflicts": r.conflicts.len(), "changed_there": r.changed_there.len(), "only_there": r.only_there.len(),
        },
        "added": cut(&r.added), "changed": cut(&r.changed), "deleted": cut(&r.deleted),
        "renamed": r.renamed.iter().take(limit).map(|(a, b)| json!({"from": a, "to": b})).collect::<Vec<_>>(),
        "conflicts": pairs(&r.conflicts, "path", "saved_as"),
        "changed_there": cut(&r.changed_there), "only_there": cut(&r.only_there), "deleted_there": cut(&r.deleted_there),
        "held_back": cut(&r.files_held_back), "blocked": reasons(&r.blocked),
        "skipped_secrets": cut(&o.scan.secrets), "tracked_secrets": cut(&o.scan.tracked_secrets),
        "skipped": reasons(&o.scan.skipped),
        "git": git, "at_risk": risk, "backup_id": r.backup_id, "restore_command": restore,
        "changed_anything": !opts.dry_run && o.changed,
        "warnings": r.warnings, "truncated": truncated,
        "bytes_sent": o.bytes_sent, "seconds": (seconds * 1000.0).round() / 1000.0,
    });

    let mut t = String::new();
    let shown = limit.min(20);
    let mut section = |title: &str, lines: Vec<String>| {
        if !lines.is_empty() {
            t += &format!("{title} ({}):\n", lines.len());
            lines.iter().take(shown).for_each(|l| t += &format!("  {l}\n"));
            if lines.len() > shown {
                t += &format!("  ...and {} more (--full lists all)\n", lines.len() - shown);
            }
        }
    };
    let would = if opts.dry_run { "Would be " } else { "" };
    let title = |s: &str| if would.is_empty() { format!("{}{}", s[..1].to_uppercase(), &s[1..]) } else { format!("{would}{s}") };
    section(&title("added"), r.added.clone());
    section(&title("changed"), r.changed.clone());
    section(&title("deleted"), r.deleted.clone());
    section(&title("renamed"), r.renamed.iter().map(|(a, b)| format!("{a} to {b}")).collect());
    section("Changed on both PCs, both kept", r.conflicts.iter().map(|c| format!("{} (yours: {})", c.path, c.copy)).collect());
    section("Newer there, left alone", r.changed_there.clone());
    section("Only there, left alone", r.only_there.clone());
    section("Deleted there, left deleted", r.deleted_there.clone());
    section("Held back until you merge", r.files_held_back.clone());
    section("Blocked", r.blocked.iter().map(|(p, w)| format!("{p}: {w}")).collect());
    if let Some(g) = &r.git {
        section(&title("added branches and tags").replace("Added branches", "Branches"), g.added.clone());
        section(&title("moved branches"), g.updated.clone());
        section(&title("removed branches and tags"), g.removed.clone());
        section(
            "Branches with new commits on both PCs",
            g.diverged.iter().map(|c| format!("{} (yours is there as {})", c.path, c.copy)).collect(),
        );
        section("Branches newer there, left alone", g.newer_there.clone());
        section("Tags that differ, left alone", g.different_tags.clone());
    }
    section("Skipped, looks like a secret", o.scan.secrets.clone());
    section("Synced although it looks like a secret, because Git tracks it", o.scan.tracked_secrets.clone());
    section("Skipped", o.scan.skipped.iter().map(|(p, w)| format!("{p}: {w}")).collect());
    section("Warnings", r.warnings.clone());
    if opts.dry_run && !r.at_risk.is_empty() {
        t += &format!(
            "WARNING: {} has work that is not on this PC. --overwrite would back it up, then remove it:\n{}",
            o.device,
            risk_text(&r.at_risk, shown)
        );
    }
    let nothing = r.added.is_empty() && r.changed.is_empty() && r.deleted.is_empty() && r.conflicts.is_empty() && r.renamed.is_empty();
    t += &if opts.dry_run {
        format!("Dry run: nothing was changed on {} ({}).\n", o.device, r.path)
    } else if nothing {
        format!("No files needed syncing to {} ({}).\n", o.device, r.path)
    } else {
        format!("Synced to {} ({}) over {} in {seconds:.1} s.\n", o.device, r.path, o.via)
    };
    if let Some(c) = &restore {
        t += &format!("Backup made. To undo, run this on {}:\n  {c}\n", o.device);
    }
    output(json, t)
}

fn run_restore(config: &Config, a: RestoreArgs) -> Result<Output> {
    let path = match &a.path {
        Some(p) => std::path::absolute(p),
        None => std::env::current_dir(),
    }
    .map_err(|e| Error::new(Kind::Usage, e.to_string()))?;
    let Some(id) = a.id else {
        let folder = Folder::at(&path);
        let all = apply::list(&folder);
        let list: Vec<Value> = all
            .iter()
            .map(|b| json!({"id": b.id, "created": b.created, "reason": b.reason, "files": b.files.len(), "finished": b.done}))
            .collect();
        let mut text: String = all.iter().map(|b| format!("{}  {}  {}\n", b.id, b.reason, plural(b.files.len(), "file"))).collect();
        if all.is_empty() {
            text = format!("No backups in {}", path.display());
        }
        return output(json!({"folder": path.display().to_string(), "backups": list}), text);
    };
    let has = |f: &Folder| apply::list(f).iter().any(|b| b.id == id);
    let mut folder = Folder::at(&path);
    if a.path.is_none() && !has(&folder) {
        // The ID is unique, so it is enough to find the folder.
        let root = config.settings()?.root;
        let found =
            root.and_then(|r| std::fs::read_dir(r).ok()).into_iter().flatten().flatten().map(|e| Folder::at(&e.path())).find(|f| has(f));
        folder = found.ok_or_else(|| {
            Error::new(
                Kind::Usage,
                format!("backup {id} was not found. Run this on the PC that was changed, or give the folder with --path"),
            )
        })?;
    }
    let git = folder.git(&config.home)?;
    let r = apply::restore(&folder, &git, &id)?;
    let mut text = format!(
        "Restored {} in {}: {} brought back, {} removed.\n",
        id,
        folder.path.display(),
        plural(r.restored.len(), "file"),
        plural(r.removed.len(), "added file")
    );
    if !r.branches.is_empty() {
        text += &format!("Branches and tags put back: {}\n", r.branches.join(", "));
    }
    if !r.kept.is_empty() {
        text += &format!("Kept, because they were edited since: {}\n", r.kept.join(", "));
    }
    if let Some(u) = &r.undo_id {
        text += &format!("To undo this restore: agentsend restore {u}\n");
    }
    output(
        json!({
            "folder": folder.path.display().to_string(), "restored": r.restored, "removed": r.removed, "kept": r.kept,
            "branches": r.branches, "head": r.head, "undo_id": r.undo_id,
        }),
        text,
    )
}
