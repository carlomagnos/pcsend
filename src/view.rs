//! Draws the app. Uses the terminal's own colors, so it fits light and dark themes.

use crate::app::{App, Online, Pairing, Screen, Sending, Tone};
use crate::error::{Error, Kind};
use crate::look::{self, DONE, OFF, ON, ago, plural, size};
use crate::picker::{HERE, Picker, Want, is_path};
use crate::send::Outcome;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use std::path::{Path, PathBuf};
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const ACCENT: Color = Color::Cyan;
const DIM: Style = Style::new().fg(Color::DarkGray);
const WIDEST: u16 = 92;

type Lines = Vec<Line<'static>>;
type Keys = Vec<(&'static str, String)>;

/// Cuts text to a width in columns. Wide characters take two.
fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.into();
    }
    let mut used = 0;
    let fits = |c: &char| {
        used += c.width().unwrap_or(0);
        used < width
    };
    text.chars().take_while(fits).collect::<String>() + if width > 0 { "…" } else { "" }
}

/// Cuts the start instead, because the end of a path says more.
fn cut_start(text: &str, width: usize) -> String {
    let back: String = text.chars().rev().collect();
    cut(&back, width).chars().rev().collect()
}

/// Breaks text between words.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let last = lines.last_mut().expect("never empty");
        if last.is_empty() {
            *last = cut(word, width);
        } else if last.width() + 1 + word.width() <= width {
            *last += &format!(" {word}");
        } else {
            lines.push(cut(word, width));
        }
    }
    lines
}

/// Text on the left and right edge. The left one gives way.
fn sides(mark: Span<'static>, left: &str, style: Style, right: Vec<Span<'static>>, width: usize) -> Line<'static> {
    let taken = mark.width() + right.iter().map(Span::width).sum::<usize>();
    let left = cut(left, width.saturating_sub(taken + 2));
    let gap = width.saturating_sub(taken + left.width());
    let mut line = vec![mark, Span::styled(left, style), " ".repeat(gap).into()];
    line.extend(right);
    line.into()
}

fn title(text: impl Into<String>) -> Line<'static> {
    Line::from(text.into().bold())
}

fn dim(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), DIM)
}

fn marker(on: bool) -> Span<'static> {
    if on { "› ".fg(ACCENT).bold() } else { "  ".into() }
}

fn row_style(on: bool) -> Style {
    if on { Style::new().fg(ACCENT).add_modifier(Modifier::BOLD) } else { Style::new() }
}

fn wrapped(text: &str, width: usize, style: Style) -> Lines {
    wrap(text, width).into_iter().map(|l| Line::styled(l, style)).collect()
}

fn keys(list: &[(&'static str, &str)]) -> Keys {
    list.iter().map(|(k, what)| (*k, what.to_string())).collect()
}

/// A bar where something moves, for work without a known end.
fn moving(app: &App, width: usize) -> Line<'static> {
    let size = 6.min(width);
    let steps = (width - size).max(1) * 2;
    let at = (app.start.elapsed().as_millis() / 45) as usize % steps;
    let at = if at > width - size { steps - at } else { at };
    vec![dim("░".repeat(at)), "█".repeat(size).fg(ACCENT), dim("░".repeat(width - size - at))].into()
}

/// First name, and how many more there are.
fn what(files: &[PathBuf]) -> String {
    let first = files.first().and_then(|f| f.file_name()).map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    match files.len() {
        0 | 1 => first,
        n => format!("{first} and {} more", n - 1),
    }
}

fn short(path: &Path) -> String {
    let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
    match home.as_ref().and_then(|h| path.strip_prefix(h).ok()) {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~\\{}", rest.display()),
        None => path.display().to_string(),
    }
}

pub fn draw(f: &mut Frame, app: &App) {
    let all = f.area();
    if all.width < 44 || all.height < 14 {
        return f.render_widget(Paragraph::new("Make this window a little bigger"), all);
    }
    let area = Rect { x: 2, y: 1, width: (all.width - 4).min(WIDEST), height: all.height - 2 };
    let width = usize::from(area.width);
    // Title, empty line, content, empty line, message, keys.
    let room = usize::from(area.height) - 5;
    let (body, keys) = match &app.screen {
        Screen::Home => home(app, width, room),
        Screen::OldLogin => {
            let mut t = vec![title("Remove the old background receiver?"), Line::default()];
            t.extend(wrapped(
                "An older pcsend still starts when you log in. It is not needed: pcsend now receives only while it is open.",
                width,
                Style::new(),
            ));
            t.push(Line::default());
            t.extend(wrapped("Windows asks for admin approval.", width, DIM));
            (t, keys(&[("Enter", "remove"), ("Esc", "not now")]))
        }
        Screen::Pick(p) => pick(app, p, width, room),
        Screen::Sending(s) => sending(app, s, width),
        Screen::Done(o, time) => done(o, *time, width, room),
        Screen::Failed { to, files, error } => failed(to, files, error, width),
        Screen::Pair(p) => pair(app, p, width, room),
        Screen::Settings { row, busy } => settings(app, *row, *busy, width),
        Screen::Texts { row, top } => texts(app, *row, *top, width, room),
    };
    let line = |n: u16| Rect { y: area.y + n, height: 1, ..area };
    f.render_widget(sides("pcsend".fg(ACCENT).bold(), "", DIM, vec![dim(app.name.clone())], width), line(0));
    f.render_widget(Paragraph::new(body), Rect { y: area.y + 2, height: room as u16, ..area });
    if let Some((tone, text, _)) = &app.notice {
        let color = match tone {
            Tone::Good => Style::new().fg(Color::Green),
            Tone::Plain => Style::new(),
            Tone::Bad => Style::new().fg(Color::Red),
        };
        f.render_widget(Line::styled(cut(text, width), color), line(area.height - 2));
    }
    f.render_widget(footer(keys, width), line(area.height - 1));
}

/// Leaves out keys from the middle if there is no room. The first and last matter most.
fn footer(mut keys: Keys, width: usize) -> Line<'static> {
    let size = |k: &Keys| k.iter().map(|(a, b)| a.width() + b.width() + 1).sum::<usize>() + 3 * k.len().saturating_sub(1);
    while size(&keys) > width && keys.len() > 2 {
        keys.remove(keys.len() - 2);
    }
    let mut line = vec![];
    for (key, what) in keys {
        if !line.is_empty() {
            line.push(Span::raw("   "));
        }
        line.extend([key.bold(), dim(format!(" {what}"))]);
    }
    line.into()
}

fn home(app: &App, width: usize, room: usize) -> (Lines, Keys) {
    let mut t: Lines = vec![];
    if !app.files.is_empty() {
        t.push(title(cut(&format!("Send {} to", what(&app.files)), width)));
    } else if app.pcs.is_empty() && app.phones.is_empty() {
        t.push(title("Welcome"));
        t.extend(wrapped(
            "Send files between your phone and PCs. Pair a phone by scanning a code, or open pcsend on another PC.",
            width,
            DIM,
        ));
    } else {
        t.push(title("Connected"));
    }
    t.push(Line::default());
    // The receiving line and the inbox stay visible with many PCs.
    let most = (room.saturating_sub(9 + app.phones.len())).max(2);
    let first = (app.row.min(app.pcs.len()) + 1).saturating_sub(most);
    for (i, pc) in app.pcs.iter().enumerate().skip(first).take(most) {
        let (dot, state) = match pc.online {
            Online::Yes(via) => (ON.fg(Color::Green), dim(format!("online, {}", look::network(via)))),
            Online::No => (dim(OFF), dim("offline")),
            Online::Checking => (dim(OFF), dim("checking")),
        };
        let mut line = sides(marker(i == app.row), &format!("  {}", pc.peer.name), row_style(i == app.row), vec![state], width);
        // The dot keeps its own color.
        if let Some(name) = line.spans.get_mut(1) {
            name.content = name.content.trim_start().to_string().into();
        }
        line.spans.insert(1, " ".into());
        line.spans.insert(1, dot);
        t.push(line);
    }
    for (i, p) in app.phones.iter().enumerate() {
        let on = app.row == app.pcs.len() + i;
        let (dot, state) = match (&p.now, p.away) {
            (Some((name, percent, speed)), false) => {
                let speed = speed.map(|s| format!("   {}/s", size(s))).unwrap_or_default();
                (ON.fg(ACCENT), format!("{}   {percent:>3}%{speed}", cut(name, width / 3)).into())
            }
            (Some((_, percent, _)), true) => (OFF.fg(Color::Yellow), dim(format!("paused at {percent}%. Unlock it to continue"))),
            (None, _) if p.waiting > 0 => {
                (OFF.fg(Color::Yellow), format!("open the page there to get {}", plural(p.waiting, "file")).into())
            }
            (None, _) if p.texts > 0 => (OFF.fg(Color::Yellow), "open the page there to get the text".into()),
            (None, true) => (dim(OFF), dim("asleep, open the page there")),
            (None, false) => {
                let count = |n: usize, what: &str| (n > 0).then(|| format!("{} {what}", plural(n, "file")));
                let both: Vec<String> = [count(p.arrived, "arrived"), count(p.sent, "sent")].into_iter().flatten().collect();
                (ON.fg(Color::Green), dim(if both.is_empty() { "connected".into() } else { both.join(", ") }))
            }
        };
        let mut line = sides("    ".into(), &p.name, row_style(on), vec![state], width);
        line.spans.splice(0..1, [marker(on), dot, " ".into()]);
        t.push(line);
    }
    let pair = app.row >= app.last_row();
    let text = if app.pcs.is_empty() { "Pair a phone or PC" } else { "Pair another phone or PC" };
    t.push(vec![marker(pair), dim("+ "), Span::styled(text, row_style(pair))].into());

    t.extend([
        Line::default(),
        sides("Saves to".bold(), "", DIM, vec![dim(cut_start(&short(&app.inbox), width.saturating_sub(12)))], width),
    ]);
    let state = match &app.deaf {
        _ if app.arriving => vec![ON.fg(ACCENT), " Something is arriving".into()].into(),
        Some(why) => vec![OFF.fg(Color::Yellow), cut(&format!(" Other PCs cannot send here: {why}"), width - 1).into()].into(),
        _ if app.setup.as_ref().is_some_and(|s| !s.warnings.is_empty()) => {
            vec![ON.fg(Color::Yellow), " Receiving, but something may block it. See settings".into()].into()
        }
        _ => vec![ON.fg(Color::Green), dim(" Ready to receive")].into(),
    };
    t.push(state);
    if let Some(new) = app.texts.first() {
        let more = if app.texts.len() > 1 { format!("{} texts   ", app.texts.len()) } else { String::new() };
        let from = dim(format!("{more}{}  {:>12}", cut(&new.from, 20), ago(new.when)));
        t.push(sides("“ ".fg(ACCENT).bold(), &new.text.first_line(), Style::new(), vec![from], width));
    }
    let left = room.saturating_sub(t.len());
    match app.arrivals.as_deref() {
        Some([]) => t.push(Line::styled("  Files that arrive appear here", DIM)),
        Some(all) => t.extend(all.iter().take(left).map(|a| {
            let size = if a.folder { "folder".into() } else { size(a.size) };
            sides("  ".into(), &a.name, Style::new(), vec![dim(format!("{size:>9}  {:>12}", ago(a.when)))], width)
        })),
        None => {}
    }
    let enter = if pair { "pair" } else { "send" };
    let last = if app.files.is_empty() { ("q", "quit") } else { ("Esc", "cancel") };
    let mut k = keys(&[("Enter", enter)]);
    if !app.texts.is_empty() {
        k.extend(keys(&[("c", "copy"), ("t", "texts")]));
    }
    if !pair || app.last_row() == 1 {
        k.extend(keys(&[("v", "send text")]));
    }
    k.extend(keys(&[("s", "settings")]));
    if !pair {
        k.extend(keys(&[("p", "pair"), ("x", "disconnect")]));
    }
    k.extend(keys(&[("o", "open folder")]));
    k.push((last.0, last.1.into()));
    (t, k)
}

/// The list, and below it the selected text as it is.
fn texts(app: &App, row: usize, top: usize, width: usize, room: usize) -> (Lines, Keys) {
    let mut t = vec![title("Texts"), Line::default()];
    let rows = app.texts.len().min((room / 3).max(2));
    let first = (row + 1).saturating_sub(rows);
    for (i, got) in app.texts.iter().enumerate().skip(first).take(rows) {
        let from = dim(format!("{}  {:>12}", cut(&got.from, 20), ago(got.when)));
        t.push(sides(marker(i == row), &got.text.first_line(), row_style(i == row), vec![from], width));
    }
    t.push(Line::default());
    let left = room.saturating_sub(t.len() + 1).max(1);
    app.page.set(left);
    if let Some(got) = app.texts.get(row) {
        let count = got.text.plain.lines().count();
        let top = top.min(count.saturating_sub(left));
        for line in got.text.plain.lines().skip(top).take(left) {
            // A terminal would act on some characters, and cannot show tabs.
            let clean = line.chars().take(1000).collect::<String>().replace('\t', "    ").replace(char::is_control, "");
            t.push(Line::from(cut(&clean, width)));
        }
        t.resize(room.saturating_sub(1), Line::default());
        let mut about = if got.text.html.is_some() { "With formatting".to_string() } else { "Plain text".to_string() };
        if count > left {
            about += &format!(", lines {} to {} of {count}", top + 1, top + left);
        }
        t.push(Line::styled(about, DIM));
    }
    let mut k = keys(&[("Enter", "copy"), ("s", "save as .md"), ("x", "remove")]);
    if app.page.get() < app.texts.get(row).map_or(0, |g| g.text.plain.lines().count()) {
        k.extend(keys(&[("PgDn", "more")]));
    }
    k.extend(keys(&[("Esc", "back")]));
    (t, k)
}

fn pick(app: &App, p: &Picker, width: usize, room: usize) -> (Lines, Keys) {
    let place = p.dir.as_deref().map_or("Drives".into(), short);
    let saving = p.want == Want::Folder;
    let mut t = vec![title(if saving { "Where to save files".into() } else { format!("Send to {}", p.to) })];
    let order = if p.newest { "newest first" } else { "by name" };
    t.push(sides("".into(), &cut_start(&place, width.saturating_sub(16)), DIM, vec![dim(order)], width));
    t.push(if p.text.is_empty() {
        vec!["/ ".fg(ACCENT), dim(if saving { "type to filter, or type a path" } else { "type to filter, or drop files on this window" })]
            .into()
    } else {
        vec!["/ ".fg(ACCENT), cut_start(&p.text, width.saturating_sub(4)).into(), "▌".fg(ACCENT)].into()
    });
    t.push(Line::default());
    let rows = room.saturating_sub(t.len() + 2).max(1);
    app.page.set(rows);
    let count = p.entries().len();
    let first = p.row.saturating_sub(rows / 2).min(count.saturating_sub(rows));
    for (i, e) in p.entries().enumerate().skip(first).take(rows) {
        let on = i == p.row;
        let chosen = p.is_chosen(e);
        let mark = if chosen { format!("{DONE} ").fg(Color::Green) } else { "  ".into() };
        let name = if e.folder && p.dir.is_some() && e.name != HERE { format!("{}\\", e.name) } else { e.name.clone() };
        let details = if e.folder { String::new() } else { size(e.size) };
        let when = e.modified.map(ago).unwrap_or_default();
        let mut line = sides(mark, &name, row_style(on), vec![dim(format!("{details:>9}  {when:>12}"))], width - 2);
        line.spans.insert(0, marker(on));
        t.push(line);
    }
    if count == 0 {
        t.push(Line::styled(if p.text.is_empty() { "  This folder is empty" } else { "  Nothing matches" }, DIM));
    }
    t.resize(room.saturating_sub(1), Line::default());
    t.push(if let Some(e) = &p.problem {
        Line::styled(cut(e, width), Color::Red)
    } else if !p.chosen.is_empty() {
        let names: Vec<_> = p.chosen.iter().filter_map(|c| c.file_name()).map(|n| n.to_string_lossy()).collect();
        let text = format!(" selected: {}", names.join(", "));
        vec![p.chosen.len().to_string().fg(Color::Green).bold(), cut(&text, width - 4).into()].into()
    } else if count > rows {
        Line::styled(format!("{} of {count}", p.row + 1), DIM)
    } else {
        Line::default()
    });
    let enter = match p.chosen.len() {
        _ if saving && p.current().is_some_and(|e| e.name == HERE) && !is_path(&p.text) => "save here".into(),
        _ if saving => "open".into(),
        _ if is_path(&p.text) => "add".into(),
        0 if p.want == Want::Files && p.current().is_some_and(|e| e.folder) => "open".into(),
        _ if p.dir.is_none() => "open".into(),
        0 => "send this".into(),
        n => format!("send {}", plural(n, "item")),
    };
    let back = if !p.text.is_empty() {
        "clear"
    } else if !p.chosen.is_empty() {
        "unselect"
    } else {
        "back"
    };
    let sort = if p.newest { "by name" } else { "newest first" };
    let mut k: Keys = if count == 0 && p.chosen.is_empty() && !is_path(&p.text) { vec![] } else { vec![("Enter", enter)] };
    if saving {
        k.extend(keys(&[("← →", "folders")]));
    } else if p.dir.is_some() {
        k.extend(keys(&[("Space", "select"), ("← →", "folders"), ("Tab", sort), ("Ctrl+A", "all")]));
    }
    k.push(("Esc", back.into()));
    (t, k)
}

fn sending(app: &App, s: &Sending, width: usize) -> (Lines, Keys) {
    let bar = width.min(64);
    let mut t = vec![title(format!("Sending to {}", s.to)), Line::styled(cut(&what(&s.files), width), DIM), Line::default()];
    if s.stopping {
        t.extend([moving(app, bar), Line::default(), Line::from("Stopping")]);
        return (t, keys(&[("Esc", "do not wait")]));
    }
    if s.meter.total == 0 {
        let text = if s.start.elapsed() < Duration::from_millis(1500) { "Connecting" } else { "Connecting and reading files" };
        t.extend([moving(app, bar), Line::default(), Line::styled(text, DIM)]);
    } else if s.meter.done >= s.meter.total {
        t.extend([moving(app, bar), Line::default(), Line::styled("Finishing on the other PC", DIM)]);
    } else {
        let (full, empty) = look::bar(bar - 6, s.meter.done, s.meter.total);
        t.push(vec![full.fg(ACCENT), dim(empty), format!(" {:>3}%", s.meter.percent()).bold()].into());
        t.push(Line::default());
        t.push(Line::from(cut(&s.meter.details().join("   "), width)));
    }
    (t, keys(&[("Esc", "stop")]))
}

fn done(o: &Outcome, time: Duration, width: usize, room: usize) -> (Lines, Keys) {
    let nothing = o.saved.iter().all(|s| s.already);
    let head = if nothing { format!("{} already has everything", o.device) } else { format!("Sent to {}", o.device) };
    let mut t = vec![Line::from(vec![format!("{DONE} ").fg(Color::Green).bold(), head.bold()])];
    let secs = time.as_secs_f64();
    t.push(Line::styled(
        if nothing {
            "Nothing had to be sent".into()
        } else {
            let speed = if secs > 0.5 { format!(", {}/s", size((o.bytes as f64 / secs) as u64)) } else { String::new() };
            format!("{}, {} in {secs:.1} s{speed}, {}", plural(o.files, "file"), size(o.bytes), look::network(&o.via))
        },
        DIM,
    ));
    t.push(Line::default());
    let rows = room.saturating_sub(t.len());
    let skipped = if o.skipped.is_empty() { 0 } else { (o.skipped.len() + 2).min(rows / 2) };
    let list = |t: &mut Lines, lines: Lines, rows: usize| {
        let more = lines.len().saturating_sub(rows);
        let shown = if more > 0 { rows.saturating_sub(1) } else { rows };
        let left = lines.len() - shown.min(lines.len());
        t.extend(lines.into_iter().take(shown));
        if left > 0 {
            t.push(Line::styled(format!("  and {left} more"), DIM));
        }
    };
    let saved = o.saved.iter().map(|s| {
        let name = Path::new(&s.path).file_name().map_or(s.name.clone(), |n| n.to_string_lossy().into_owned());
        let note = match (s.already, name == s.name) {
            (true, _) => "already there".to_string(),
            (_, true) => String::new(),
            // The name was taken, and nothing is ever replaced.
            _ => format!("saved as {name}"),
        };
        let note = cut(&note, width / 2);
        sides("  ".into(), &s.name, Style::new(), vec![dim(note)], width)
    });
    list(&mut t, saved.collect(), rows - skipped);
    if skipped > 0 {
        t.extend([Line::default(), Line::styled(format!("{} left out", plural(o.skipped.len(), "item")), Color::Yellow)]);
        let lines = o.skipped.iter().map(|(p, why)| {
            let name = cut(&Path::new(p).file_name().map_or(p.clone(), |n| n.to_string_lossy().into_owned()), width / 3);
            let why = why.replace("Add --include-secrets to send it", "To send it anyway, select the file itself");
            let why = cut(&why, width.saturating_sub(name.width() + 4));
            Line::from(vec!["  ".into(), name.into(), dim(format!("  {why}"))])
        });
        list(&mut t, lines.collect(), skipped - 2);
    }
    (t, keys(&[("Enter", "done"), ("s", "send more"), ("q", "quit")]))
}

fn failed(to: &str, files: &[PathBuf], e: &Error, width: usize) -> (Lines, Keys) {
    let head = match e.kind {
        Kind::DeviceOffline => format!("{to} did not answer"),
        Kind::Interrupted | Kind::Checksum => "The transfer was interrupted".into(),
        Kind::DiskFull => format!("{to} has no room for this"),
        _ => "This could not be sent".into(),
    };
    let mut t = vec![Line::from(head.fg(Color::Red).bold()), Line::styled(cut(&what(files), width), DIM), Line::default()];
    let help: &[&str] = match e.kind {
        Kind::DeviceOffline => &[
            "Is it on, and on the same network or Tailscale?",
            "Open pcsend there. It should say Ready to receive.",
            "If it does and this still fails, open its settings and set up the firewall.",
        ],
        Kind::Interrupted | Kind::Checksum => &["What arrived is kept. Try again to continue from there."],
        Kind::NotPaired => &["Pair the two PCs again."],
        _ => &[],
    };
    if e.kind != Kind::DeviceOffline {
        t.extend(wrapped(&e.message, width, Style::new()));
        t.push(Line::default());
    }
    help.iter().for_each(|h| t.extend(wrapped(h, width, DIM)));
    (t, keys(&[("Enter", "try again"), ("Esc", "back")]))
}

/// The code as blocks, the same shapes as on the phone. Each character is two dots, one above the other.
fn big(code: &str) -> Vec<String> {
    const DIGITS: [[u8; 6]; 10] = [
        [7, 5, 5, 5, 7, 0],
        [2, 6, 2, 2, 7, 0],
        [7, 1, 7, 4, 7, 0],
        [7, 1, 7, 1, 7, 0],
        [5, 5, 7, 1, 1, 0],
        [7, 4, 7, 1, 7, 0],
        [7, 4, 7, 5, 7, 0],
        [7, 1, 1, 1, 1, 0],
        [7, 5, 7, 5, 7, 0],
        [7, 5, 7, 1, 7, 0],
    ];
    let digits: Vec<usize> = code.chars().filter_map(|c| c.to_digit(10)).map(|d| d as usize).collect();
    let row = |r: usize| {
        let mut line = String::new();
        for (i, d) in digits.iter().enumerate() {
            line += ["", "  ", "  ", "    ", "  ", "  "][i % 6];
            for bit in (0..3).rev() {
                let on = |r: usize| DIGITS[*d][r] >> bit & 1 == 1;
                let c = match (on(r * 2), on(r * 2 + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    _ => ' ',
                };
                line.extend([c, c]);
            }
        }
        line
    };
    (0..3).map(row).collect()
}

fn pair(app: &App, p: &Pairing, width: usize, room: usize) -> (Lines, Keys) {
    let side = p.qr.first().map_or(0, |l| l.width());
    let with_qr = side > 0 && width >= side + 3 + 42 && room > p.qr.len();
    let wide = if with_qr { width - side - 3 } else { width };

    let mut t: Lines = vec![];
    if let Some(code) = &p.code {
        let blocks = big(code);
        if blocks[0].width() <= wide {
            t.extend(blocks.into_iter().map(|l| Line::from(l.fg(ACCENT))));
        } else {
            t.push(Line::from(format!("{} {}", &code[..3], &code[3..]).fg(ACCENT).bold()));
        }
        let secs = p.left.as_secs();
        t.extend([Line::styled(format!("New code in {}:{:02}", secs / 60, secs % 60), DIM), Line::default()]);
    }
    if let Some(link) = &p.link {
        if with_qr {
            t.push(vec!["Phone  ".bold(), "Scan the QR code to connect".into()].into());
            t.push("       Or type the code at".into());
        } else {
            t.push(vec!["Phone  ".bold(), "Open this, then enter the code".into()].into());
        }
        t.extend([vec!["       ".into(), link.clone().fg(ACCENT)].into(), Line::default()]);
        t.push(vec!["PC     ".bold(), "Open pcsend, press ".into(), "p".bold(), ", type the code".into()].into());
        t.push(Line::default());
    }
    // Entering the code of another PC, on the same screen.
    let mut slots = vec!["Or type the other PC's code  ".into()];
    for i in 0..6 {
        slots.push(match p.typed.chars().nth(i) {
            Some(c) => c.to_string().fg(ACCENT).bold(),
            None if i == p.typed.len() && !p.at_address => "_".fg(ACCENT),
            None => dim("_"),
        });
        slots.push(if i == 2 { "  " } else { " " }.into());
    }
    t.push(slots.into());
    if p.at_address || !p.address.is_empty() {
        let cursor = if p.at_address { "▌".fg(ACCENT) } else { "".into() };
        t.push(vec!["at IP address  ".into(), p.address.clone().fg(ACCENT), cursor].into());
    }
    if p.busy {
        t.extend([moving(app, wide.min(40)), Line::styled("Looking for the other PC", DIM)]);
    } else if let Some(problem) = &p.problem {
        t.extend(wrapped(problem, wide, Style::new().fg(Color::Red)));
    }

    let mut all = vec![title("Pair a phone or PC"), Line::default()];
    if with_qr {
        // Black on white in every theme, so cameras can read it.
        let paper = Style::new().fg(Color::Rgb(0, 0, 0)).bg(Color::Rgb(255, 255, 255));
        for i in 0..p.qr.len().max(t.len()) {
            let left = p.qr.get(i).map_or(" ".repeat(side).into(), |l| Span::styled(l.clone(), paper));
            let mut line = vec![left, "   ".into()];
            line.extend(t.get(i).cloned().unwrap_or_default().spans);
            all.push(line.into());
        }
    } else {
        all.extend(t);
        if side > 0 && all.len() < room {
            all.push(Line::styled("Make this window bigger to see a QR code", DIM));
        }
    }
    let tab = if p.at_address { "back to the code" } else { "use an IP address" };
    let back = if p.typed.is_empty() || p.busy { "back" } else { "clear" };
    (all, if p.busy { keys(&[("Esc", back)]) } else { keys(&[("0-9", "enter a code"), ("Tab", tab), ("Esc", back)]) })
}

fn settings(app: &App, row: usize, busy: Option<&'static str>, width: usize) -> (Lines, Keys) {
    let mut t = vec![title("Settings"), Line::default()];
    let state = |v: Option<bool>, yes: &'static str, no: &'static str| match v {
        Some(true) => yes.fg(Color::Green),
        Some(false) => no.fg(Color::Yellow),
        None => dim("checking"),
    };
    let setup = app.setup.as_ref();
    let rows = [
        ("Save files to", dim(cut_start(&short(&app.inbox), width.saturating_sub(18)))),
        ("Allow in the firewall", state(setup.map(|s| s.firewall), "allowed", "not allowed")),
        ("Right-click menu in Explorer", setup.map_or(dim("checking"), |s| if s.menu { "on".fg(Color::Green) } else { dim("off") })),
    ];
    for (i, (name, value)) in rows.into_iter().enumerate() {
        t.push(sides(marker(i == row), name, row_style(i == row), vec![value], width));
    }
    t.push(Line::default());
    if let Some(b) = busy {
        t.extend([moving(app, width.min(46)), Line::default(), Line::from(b)]);
    } else {
        let help = match row {
            1 => "Lets phones and other PCs reach this one while pcsend is open. Windows asks for admin approval.",
            2 => "Adds Send with pcsend when you right-click files or folders. On Windows 11 it is under Show more options.",
            _ => "The folder for everything that arrives, from phones and PCs.",
        };
        t.extend(wrapped(help, width, DIM));
        for w in setup.iter().flat_map(|s| &s.warnings) {
            t.push(Line::default());
            t.extend(wrapped(w, width, Style::new().fg(Color::Yellow)));
        }
    }
    (t, if busy.is_some() { keys(&[("Esc", "back")]) } else { keys(&[("Enter", "change"), ("o", "open folder"), ("Esc", "back")]) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Arrival, Msg, Setup};
    use crate::config::{Config, Peer};
    use crate::send::Saved;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::time::{Instant, SystemTime};

    fn app(home: &Path) -> App {
        let config = Config::at(home.into());
        for (id, name) in [("1", "laptop"), ("2", "living-room")] {
            let peer = Peer { id: id.into(), name: name.into(), fingerprint: String::new(), addresses: vec![] };
            config.add_peer(peer);
        }
        let mut app = App::new(config, vec![], std::sync::mpsc::channel().0).unwrap();
        app.name = "desktop".into();
        app.inbox = PathBuf::from(r"C:\Users\someone\Downloads\pcsend");
        app.message(Msg::Online("1".into(), Online::Yes("lan")));
        app.message(Msg::Online("2".into(), Online::No));
        let day = Duration::from_secs(86_400);
        let arrival = |name: &str, folder, size, back| Arrival { name: name.into(), folder, size, when: SystemTime::now() - back };
        app.arrivals = Some(vec![
            arrival("holiday photos", true, 0, Duration::from_secs(130)),
            arrival("a very long name that goes on and on 日本語のファイル名 and still does not end here.pdf", false, 2_500_000, day),
        ]);
        app.setup = Some(Setup { warnings: vec![], firewall: true, old_login: false, menu: false });
        let long = (1..60).map(|i| format!("• line {i}\twith a \x1b[31mtab 日本語")).collect::<Vec<_>>().join("\n");
        app.config.add_text("iPhone", crate::text::Text::new(long, Some("<ul></ul>".into())));
        app.config.add_text("living-room", crate::text::Text::new("\n  Buy milk\n    and bread".into(), None));
        app.texts = app.config.texts();
        app
    }

    fn text(app: &App, width: u16, height: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(width, height)).unwrap();
        t.draw(|f| draw(f, app)).unwrap();
        let b = t.backend().buffer();
        let line = |y| (0..width).map(|x| b[(x, y)].symbol()).collect::<String>().trim_end().to_string() + "\n";
        (0..height).map(line).collect()
    }

    fn sending_with(done: u64, stopping: bool) -> Screen {
        let mut meter = look::Meter::default();
        let now = Instant::now();
        if done > 0 {
            meter.add(now - Duration::from_secs(2), done / 2, 1_000_000_000);
            meter.add(now, done, 1_000_000_000);
        }
        Screen::Sending(Sending { to: "laptop".into(), files: vec!["a.zip".into(), "b".into()], meter, start: now, stopping })
    }

    fn screens(files: &Path) -> Vec<(&'static str, Screen)> {
        let saved = |name: &str, path: &str, already| Saved { name: name.into(), path: path.into(), already };
        let outcome = |saved| Outcome {
            saved,
            device: "laptop".into(),
            via: "lan".into(),
            files: 14,
            bytes: 620_000_000,
            bytes_sent: 1,
            skipped: vec![(r"C:\x\.env".into(), "looks like a secret. Add --include-secrets to send it".into())],
        };
        let mut picker = Picker::new("laptop", Want::Anything, Some(files.into()));
        picker.chosen = vec![files.join("clip 1.mp4"), files.join("videos")];
        let mut typed = Picker::new("laptop", Want::Anything, Some(files.into()));
        typed.paste("nothing like this");
        let failed = |kind, text: &str| Screen::Failed { to: "laptop".into(), files: vec!["a.zip".into()], error: Error::new(kind, text) };
        let pair = |typed: &str, address: &str, busy, problem: Option<&str>| {
            let link = "192.168.1.20:47812".to_string();
            Screen::Pair(Pairing {
                code: Some("482913".into()),
                left: Duration::from_secs(107),
                qr: crate::phone::qr(&link, "482913"),
                link: Some(link),
                typed: typed.into(),
                address: address.into(),
                at_address: false,
                busy,
                problem: problem.map(Into::into),
            })
        };
        vec![
            ("home", Screen::Home),
            ("old login", Screen::OldLogin),
            ("pick", Screen::Pick(picker)),
            ("folder", Screen::Pick(Picker::new("", Want::Folder, Some(files.into())))),
            ("pick nothing", Screen::Pick(typed)),
            ("drives", Screen::Pick(Picker::new("laptop", Want::Anything, None))),
            ("connecting", sending_with(0, false)),
            ("sending", sending_with(620_000_000, false)),
            ("finishing", sending_with(1_000_000_000, false)),
            ("stopping", sending_with(5, true)),
            (
                "done",
                Screen::Done(
                    outcome(vec![
                        saved("photo.jpg", r"C:\in\photo (2).jpg", false),
                        saved("videos", r"C:\in\videos", false),
                        saved("notes.txt", r"C:\in\notes.txt", true),
                    ]),
                    Duration::from_millis(5900),
                ),
            ),
            ("done many", Screen::Done(outcome((0..60).map(|i| saved(&format!("file {i}"), "x", true)).collect()), Duration::ZERO)),
            ("offline", failed(Kind::DeviceOffline, "laptop did not answer")),
            ("disk full", failed(Kind::DiskFull, "laptop: not enough disk space there: 1200 MB needed")),
            ("pair", pair("", "", false, None)),
            ("pair typing", pair("77", "", false, None)),
            ("pair busy", pair("771204", "192.168.1.30", true, None)),
            ("pair wrong", pair("", "", false, Some("No other PC is showing a code. If one is, press Tab and type its IP address"))),
            ("settings", Screen::Settings { row: 1, busy: None }),
            ("texts", Screen::Texts { row: 1, top: 0 }),
            ("settings busy", Screen::Settings { row: 0, busy: Some("Starting") }),
        ]
    }

    #[test]
    fn every_screen_fits_every_window() {
        let (home, files) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        std::fs::create_dir(files.path().join("videos")).unwrap();
        (0..40).for_each(|i| std::fs::write(files.path().join(format!("clip {i}.mp4")), "x").unwrap());
        let mut app = app(home.path());
        let mut book = String::new();
        for (name, screen) in screens(files.path()) {
            app.screen = screen;
            let shown = text(&app, 80, 24);
            book += &format!("==== {name}\n{shown}");
            // The way out is always visible.
            let out = shown.lines().nth(22).unwrap();
            assert!(["Esc", "q quit"].iter().any(|k| out.contains(k)), "{name}:\n{shown}");
            for (w, h) in [(1, 1), (20, 5), (44, 14), (60, 16), (120, 30), (250, 70)] {
                let shown = text(&app, w, h);
                if w >= 44 {
                    let out = shown.lines().nth(usize::from(h) - 2).unwrap();
                    assert!(["Esc", "q quit"].iter().any(|k| out.contains(k)), "{name} at {w}x{h}:\n{shown}");
                }
                if w == 44 {
                    book += &format!("---- {name}, small\n{shown}");
                }
            }
        }
        // For looking at them: set this to a file.
        if let Some(to) = std::env::var_os("PCSEND_TEST_SCREENS") {
            std::fs::write(to, book).unwrap();
        }
    }

    #[test]
    fn home_says_what_matters() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path());
        let shown = text(&a, 80, 24);
        for part in [
            "2 texts   living-room",
            "“ Buy milk",
            "c copy",
            "v send text",
            "p pair",
            "laptop",
            "online, local network",
            "offline",
            "Ready to receive",
            "holiday photos",
            "2 min ago",
            "1 day ago",
        ] {
            assert!(shown.contains(part), "{part}:\n{shown}");
        }
        a.deaf = Some("no port".into());
        assert!(text(&a, 80, 24).contains("Other PCs cannot send here: no port"));
        a.files = vec!["report.pdf".into()];
        assert!(text(&a, 80, 24).contains("Send report.pdf to"));
        // Many PCs do not push the rest away, and the selected one stays visible.
        for i in 10..40 {
            let peer = Peer { id: i.to_string(), name: format!("pc-{i}"), fingerprint: String::new(), addresses: vec![] };
            a.pcs.push(crate::app::Pc { peer, online: Online::No });
        }
        a.row = 25;
        let shown = text(&a, 80, 24);
        assert!(shown.contains("› ○ pc-33") && shown.contains("cannot send here"), "{shown}");
    }

    #[test]
    fn phones_show_what_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path());
        let phone = |name: &str, away, arrived, now| crate::phone::View {
            name: name.into(),
            away,
            arrived,
            sent: arrived,
            waiting: 0,
            texts: 0,
            now,
        };
        a.phones = vec![
            phone("iPhone", false, 3, Some(("IMG_2042.mov".into(), 62, Some(9_500_000)))),
            phone("iPhone 2", true, 0, Some(("IMG_1.mov".into(), 40, None))),
            phone("iPad", false, 1, None),
        ];
        let shown = text(&a, 80, 24);
        for part in ["● iPhone ", "IMG_2042.mov    62%   9.5 MB/s", "paused at 40%", "1 file arrived, 1 file sent"] {
            assert!(shown.contains(part), "{part}:\n{shown}");
        }
    }

    #[test]
    fn the_whole_qr_code_fits_a_normal_window() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = app(dir.path());
        let link = "192.168.100.100:47812".to_string();
        let qr = crate::phone::qr(&link, "482913");
        a.screen = Screen::Pair(Pairing { code: Some("482913".into()), qr: qr.clone(), link: Some(link), ..Default::default() });
        let shown = text(&a, 80, 24);
        assert!(qr.iter().all(|l| shown.contains(l.trim_end())), "{shown}");
        assert!(shown.contains("192.168.100.100:47812") && shown.contains("type the code"), "{shown}");
    }

    #[test]
    fn text_is_cut_by_columns() {
        assert_eq!((cut("short", 5), cut("longer", 5), cut("日本語", 5)), ("short".into(), "long…".into(), "日本…".into()));
        assert_eq!((cut_start("C:/a/b/c", 5), cut("x", 0)), ("…/b/c".into(), String::new()));
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
    }
}
