//! How things are written for people: sizes, times, colors and progress.

use std::collections::VecDeque;
use std::io::{IsTerminal, Write};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

/// These characters are in every Windows console font.
pub const DONE: &str = "√";
pub const ON: &str = "●";
pub const OFF: &str = "○";

pub fn size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        1_000_000..100_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        100_000_000..1_000_000_000 => format!("{:.0} MB", bytes as f64 / 1e6),
        _ => format!("{:.2} GB", bytes as f64 / 1e9),
    }
}

pub fn plural(n: usize, one: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") }
}

pub fn time_left(t: Duration) -> String {
    match t.as_secs_f64().ceil() as u64 {
        s @ 0..60 => format!("{} s left", s.max(1)),
        s @ 60..3600 => format!("{} min left", s.div_ceil(60)),
        s => format!("{} h {} min left", s / 3600, s % 3600 / 60),
    }
}

pub fn ago(then: SystemTime) -> String {
    let secs = then.elapsed().unwrap_or_default().as_secs();
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86_400 => format!("{} h ago", secs / 3600),
        _ => format!("{} ago", plural((secs / 86_400) as usize, "day")),
    }
}

pub fn network(via: &str) -> &str {
    match via {
        "lan" => "local network",
        "tailscale" => "Tailscale",
        _ => "this PC",
    }
}

/// Filled and empty part of a progress bar.
pub fn bar(width: usize, done: u64, total: u64) -> (String, String) {
    let part = if total == 0 { 1.0 } else { (done as f64 / total as f64).min(1.0) };
    let full = (width as f64 * part) as usize;
    ("█".repeat(full), "░".repeat(width - full))
}

/// Speed over the last few seconds, so it follows what happens now.
#[derive(Default)]
pub struct Meter {
    seen: VecDeque<(Instant, u64)>,
    pub done: u64,
    pub total: u64,
}

impl Meter {
    pub fn add(&mut self, now: Instant, done: u64, total: u64) {
        (self.done, self.total) = (done, total);
        self.seen.push_back((now, done));
        while self.seen.len() > 2 && now - self.seen[1].0 > Duration::from_secs(3) {
            self.seen.pop_front();
        }
    }

    pub fn percent(&self) -> u64 {
        (self.done.min(self.total) * 100).checked_div(self.total).unwrap_or(100)
    }

    /// Bytes per second. Nothing until there is enough to tell.
    pub fn speed(&self) -> Option<u64> {
        let ((start, from), (end, to)) = (self.seen.front()?, self.seen.back()?);
        let time = (*end - *start).as_secs_f64();
        (time > 0.4 && to > from).then(|| ((to - from) as f64 / time) as u64)
    }

    pub fn left(&self) -> Option<Duration> {
        let left = self.total.saturating_sub(self.done);
        self.speed().filter(|s| *s > 0 && left > 0).map(|s| Duration::from_secs_f64(left as f64 / s as f64))
    }

    pub fn details(&self) -> Vec<String> {
        let mut all = vec![format!("{} of {}", size(self.done), size(self.total))];
        all.extend(self.speed().map(|s| format!("{}/s", size(s))));
        all.extend(self.left().map(time_left));
        all
    }
}

/// Shows progress on the program's tab and taskbar button. `None` removes it.
/// Terminals that do not know this ignore it.
pub fn taskbar(percent: Option<u64>) -> String {
    match percent {
        Some(p) => format!("\x1b]9;4;1;{p}\x1b\\"),
        None => "\x1b]9;4;0;0\x1b\\".into(),
    }
}

#[derive(Clone, Copy)]
pub enum Paint {
    Bold,
    Dim,
    Good,
    Warn,
    Bad,
    Accent,
}

/// Colors only for a terminal that shows them, and never with `NO_COLOR`.
pub fn colors() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let wanted = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
        wanted && std::io::stdout().is_terminal() && ratatui::crossterm::ansi_support::supports_ansi()
    })
}

pub fn paint(p: Paint, text: impl std::fmt::Display) -> String {
    let code = match p {
        Paint::Bold => "1",
        Paint::Dim => "90",
        Paint::Good => "32",
        Paint::Warn => "33",
        Paint::Bad => "1;31",
        Paint::Accent => "36",
    };
    if colors() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_string() }
}

/// Progress on one line below a command, in a terminal only.
pub struct Progress {
    meter: Meter,
    start: Instant,
    last: Option<Instant>,
    on: bool,
}

impl Progress {
    pub fn new(on: bool) -> Progress {
        let on = on && std::io::stderr().is_terminal() && ratatui::crossterm::ansi_support::supports_ansi();
        Progress { meter: Meter::default(), start: Instant::now(), last: None, on }
    }

    pub fn show(&mut self, done: u64, total: u64) {
        let now = Instant::now();
        self.meter.add(now, done, total);
        // Short transfers finish before a bar would be useful.
        let early = now - self.start < Duration::from_millis(400);
        if !self.on || early || self.last.is_some_and(|l| now - l < Duration::from_millis(100)) {
            return;
        }
        self.last = Some(now);
        let columns = ratatui::crossterm::terminal::size().map_or(80, |s| usize::from(s.0));
        let percent = self.meter.percent();
        let (full, empty) = bar(24, done, total);
        let mut text = format!(" {percent:>3}%");
        for d in self.meter.details() {
            if 24 + text.len() + 3 + d.len() < columns {
                text += &format!("   {d}");
            }
        }
        // A line that is too long would wrap, and could not be replaced.
        let bar = if columns > 24 + text.len() { paint(Paint::Accent, full) + &paint(Paint::Dim, empty) } else { String::new() };
        eprint!("\r{bar}{text}\x1b[K{}", taskbar(Some(percent)));
        let _ = std::io::stderr().flush();
    }

    pub fn clear(&self) {
        if self.last.is_some() {
            eprint!("\r\x1b[K{}", taskbar(None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_are_easy_to_read() {
        assert_eq!([size(0), size(999), size(1500), size(2_500_000), size(1_234_000_000)], ["0 B", "999 B", "2 KB", "2.5 MB", "1.23 GB"]);
        let left = |s: u64| time_left(Duration::from_secs(s));
        assert_eq!([left(0), left(59), left(61), left(7300)], ["1 s left", "59 s left", "2 min left", "2 h 1 min left"]);
        assert_eq!([plural(1, "file"), plural(2, "file")], ["1 file", "2 files"]);
    }

    #[test]
    fn speed_follows_the_last_seconds() {
        let (mut m, start) = (Meter::default(), Instant::now());
        let at = |ms| start + Duration::from_millis(ms);
        m.add(start, 0, 1000);
        assert_eq!((m.speed(), m.left()), (None, None));
        (1..=10).for_each(|s| m.add(at(s * 1000), s * 10, 1000));
        assert_eq!(m.speed(), Some(10));
        (11..=20).for_each(|s| m.add(at(s * 1000), 100 + (s - 10) * 50, 1000));
        assert_eq!((m.speed(), m.left(), m.percent()), (Some(50), Some(Duration::from_secs(8)), 60));
    }

    #[test]
    fn bars_never_overflow() {
        for (done, total) in [(0, 0), (0, 5), (3, 5), (5, 5), (9, 5)] {
            let (a, b) = bar(10, done, total);
            assert_eq!(a.chars().count() + b.chars().count(), 10);
        }
    }
}
