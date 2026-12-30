//! Where everything goes in the window, and what is under the pointer. It knows nothing about Windows,
//! so all of it can be tested. Sizes are in pixels of a normal screen, and `draw.rs` scales them.

use crate::core::{Device, View};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

pub fn rect(x: f32, y: f32, w: f32, h: f32) -> Rect {
    Rect { x, y, w, h }
}

impl Rect {
    pub fn has(&self, x: f32, y: f32) -> bool {
        (self.x..self.x + self.w).contains(&x) && (self.y..self.y + self.h).contains(&y)
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn inset(&self, by: f32) -> Rect {
        rect(self.x + by, self.y + by, self.w - 2.0 * by, self.h - 2.0 * by)
    }
}

const BLOCKED: &str = "Windows blocks other devices until you approve pcsend.";

/// Everything that can be clicked.
#[derive(Clone, PartialEq, Debug)]
pub enum Act {
    /// Send something to this device.
    Choose(String),
    Stop(String),
    Retry(String),
    Disconnect(String),
    Pair,
    Settings,
    Back,
    /// Copies the link of the web page.
    Copy(String),
    Code,
    /// Shows the field for an address.
    ByAddress,
    Address,
    Forget,
    ChangeFolder,
    Tray(bool),
    Login(bool),
    Menu(bool),
    Receive(bool),
    /// Asks Windows again to let other devices in.
    Allow,
    ForgetLogin,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Style {
    Title,
    Strong,
    Text,
    Name,
    Percent,
    Code,
    Digit,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Color {
    Ink,
    Paper,
    Second,
    /// Borders of fields and other things that can be changed.
    Edge,
    Line,
    Fill,
    Hover,
    /// QR codes stay black on white, also in the dark.
    Black,
    White,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Align {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Glyph {
    Phone,
    Pc,
    Plus,
    Close,
    Back,
    Gear,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Shape {
    Text {
        at: Rect,
        text: String,
        style: Style,
        color: Color,
        align: Align,
        line: bool,
    },
    Fill {
        at: Rect,
        radius: f32,
        color: Color,
    },
    Edge {
        at: Rect,
        radius: f32,
        width: f32,
        color: Color,
        dashed: bool,
    },
    Glyph {
        at: Rect,
        glyph: Glyph,
        color: Color,
    },
    Qr {
        at: Rect,
        rows: Vec<String>,
    },
    /// The face is drawn in ink on paper, and in paper on ink where it is filled.
    Square {
        at: Rect,
        part: f32,
        hover: bool,
        dashed: bool,
        face: Vec<Shape>,
    },
}

/// Gives the width and height of a text that is at most this wide.
pub type Measure<'a> = &'a dyn Fn(&str, Style, f32) -> (f32, f32);

#[derive(Default)]
pub struct Page {
    pub settings: bool,
    pub typed: String,
    pub address: String,
    /// The link that was copied last.
    pub copied: Option<String>,
    pub by_address: bool,
    pub hover: Option<Act>,
    pub pressed: Option<Act>,
    pub focus: Option<Act>,
    /// The focus is only shown to people who use the keyboard.
    pub keyboard: bool,
    /// Files are held over the window, and over this device.
    pub dragging: bool,
    pub target: Option<String>,
    pub scroll: f32,
    /// How far each square is filled now, on its way to where it should be.
    pub filled: HashMap<String, f32>,
}

#[derive(Default)]
pub struct Layout {
    pub shapes: Vec<Shape>,
    /// In the order of the Tab key. Later ones are on top.
    pub hits: Vec<(Rect, Act)>,
    pub height: f32,
}

impl Layout {
    pub fn at(&self, x: f32, y: f32) -> Option<&Act> {
        self.hits.iter().rev().find(|(r, _)| r.has(x, y)).map(|(_, a)| a)
    }

    pub fn device_at(&self, x: f32, y: f32) -> Option<&str> {
        self.hits.iter().find_map(|(r, a)| match a {
            Act::Choose(id) if r.has(x, y) => Some(id.as_str()),
            _ => None,
        })
    }

    fn text(&mut self, at: Rect, text: impl Into<String>, style: Style, color: Color) {
        self.shapes.push(Shape::Text { at, text: text.into(), style, color, align: Align::Left, line: false });
    }
}

fn text(at: Rect, text: &str, style: Style, color: Color, align: Align) -> Shape {
    Shape::Text { at, text: text.into(), style, color, align, line: false }
}

struct Maker<'a> {
    page: &'a Page,
    measure: Measure<'a>,
    out: Layout,
    side: f32,
    w: f32,
    h: f32,
}

impl Maker<'_> {
    fn width(&self, text: &str, style: Style) -> f32 {
        (self.measure)(text, style, f32::MAX).0.ceil()
    }

    fn hovered(&self, act: &Act) -> bool {
        self.page.hover.as_ref() == Some(act)
    }

    /// Text that continues on new lines. Returns where the next thing can start.
    fn paragraph(&mut self, x: f32, y: f32, w: f32, text: &str, style: Style, color: Color) -> f32 {
        let h = (self.measure)(text, style, w).1.ceil();
        self.out.text(rect(x, y, w, h), text, style, color);
        y + h
    }

    fn button_width(&self, label: &str) -> f32 {
        self.width(label, Style::Strong) + 32.0
    }

    fn button(&mut self, at: Rect, label: &str, act: Act) {
        let color = if self.hovered(&act) { Color::Hover } else { Color::Fill };
        self.out.shapes.push(Shape::Fill { at, radius: at.h / 2.0, color });
        self.out.shapes.push(text(at, label, Style::Strong, Color::Ink, Align::Center));
        self.out.hits.push((at, act));
    }

    fn icon(&mut self, at: Rect, glyph: Glyph, size: f32, act: Act) {
        if self.hovered(&act) {
            self.out.shapes.push(Shape::Fill { at, radius: at.h / 2.0, color: Color::Fill });
        }
        self.out.shapes.push(Shape::Glyph { at: at.inset((at.h - size) / 2.0), glyph, color: Color::Ink });
        self.out.hits.push((at, act));
    }

    /// Text that does something when clicked.
    fn link(&mut self, x: f32, y: f32, label: &str, act: Act) -> f32 {
        let w = self.width(label, Style::Text) + 2.0;
        let at = rect(x, y, w, 28.0);
        let color = if self.hovered(&act) { Color::Ink } else { Color::Second };
        self.out.shapes.push(Shape::Text { at, text: label.into(), style: Style::Text, color, align: Align::Left, line: true });
        self.out.hits.push((at, act));
        at.bottom()
    }

    /// In the same place on every page that has it.
    fn gear(&self) -> Rect {
        rect(self.w - self.side - 30.0, 18.0, 36.0, 36.0)
    }

    fn head(&mut self, title: &str, back: bool) -> f32 {
        let mut x = self.side;
        if back {
            self.icon(rect(x - 10.0, 18.0, 36.0, 36.0), Glyph::Back, 16.0, Act::Back);
            x += 32.0;
        }
        self.out.text(rect(x, 18.0, self.gear().x - x, 36.0), title, Style::Title, Color::Ink);
        72.0
    }

    // ---- Paired devices
    fn home(&mut self, view: &View) {
        let (side, w) = (self.side, self.w);
        let gear = self.gear();
        let pair = self.button_width("Pair") + 18.0;
        let pair = rect(gear.x - pair - 8.0, 18.0, pair, 36.0);
        let title = if pair.x - side < self.width("Paired devices", Style::Title) { "Devices" } else { "Paired devices" };
        self.out.text(rect(side, 18.0, pair.x - side, 36.0), title, Style::Title, Color::Ink);
        let top = 72.0;

        // The row below the squares only says something when there is something to say.
        let (below, cancel) = match (&view.pending, &view.notice) {
            (Some(files), _) => (format!("{files}. Click a device to send."), true),
            (_, Some((text, _))) => (text.clone(), false),
            _ if !view.setup.receive => ("Only sending. Receive files is off in settings.".into(), false),
            _ => (String::new(), false),
        };
        let button = if cancel { self.button_width("Cancel") } else { 0.0 };
        let room = (w - 2.0 * side - button - 16.0).max(80.0);
        let lines = if below.is_empty() { 0.0 } else { (self.measure)(&below, Style::Text, room).1.ceil() };
        let foot = lines.max(34.0);

        let n = view.devices.len().max(1);
        let gap = 12.0;
        let room_w = w - 2.0 * side;
        let columns = (((room_w + gap) / (180.0 + gap)).floor() as usize).clamp(1, n);
        let rows = n.div_ceil(columns);
        let cell_w = ((room_w + gap) / columns as f32 - gap).min(400.0);
        // A square with a button needs room for one more line.
        let buttons = view.devices.iter().any(|d| d.retry || d.moving.is_some_and(|m| m.can_stop));
        let free = self.h - top - foot - 20.0;
        let cell_h = ((free + gap) / rows as f32 - gap).clamp(if buttons { 200.0 } else { 160.0 }, 340.0);
        for (i, d) in view.devices.iter().enumerate() {
            let at = rect(side + (i % columns) as f32 * (cell_w + gap), top + (i / columns) as f32 * (cell_h + gap), cell_w, cell_h);
            self.device(at, d);
        }
        self.add_pair(pair);
        self.icon(gear, Glyph::Gear, 20.0, Act::Settings);

        let y = top + rows as f32 * (cell_h + gap) - gap + 10.0;
        self.out.text(rect(side, y + (foot - lines) / 2.0, room, lines), below, Style::Text, Color::Ink);
        if cancel {
            self.button(rect(w - side - button, y + (foot - 34.0) / 2.0, button, 34.0), "Cancel", Act::Forget);
        }
        self.out.height = y + foot + 10.0;
    }

    fn add_pair(&mut self, at: Rect) {
        self.button(at, "", Act::Pair);
        self.out.shapes.push(Shape::Glyph { at: rect(at.x + 14.0, at.y + 12.0, 12.0, 12.0), glyph: Glyph::Plus, color: Color::Ink });
        self.out.text(rect(at.x + 34.0, at.y, at.w - 34.0, at.h), "Pair", Style::Strong, Color::Ink);
    }

    fn device(&mut self, at: Rect, d: &Device) {
        let choose = Act::Choose(d.id.clone());
        let inner = at.inset(18.0);
        let over = self.page.target.as_deref() == Some(&d.id);
        let action = match (&d.moving, d.retry) {
            (Some(m), _) if m.can_stop => Some(("Stop", Act::Stop(d.id.clone()))),
            (None, true) => Some(("Try again", Act::Retry(d.id.clone()))),
            _ => None,
        };
        let state = if self.page.dragging && d.moving.is_none() { "Drop here to send" } else { &d.state };
        let mut bottom = inner.bottom();
        if action.is_some() {
            bottom -= 44.0;
        }
        let icon = if d.phone { Glyph::Phone } else { Glyph::Pc };
        // The phone is narrower, and still starts at the same edge.
        let left = if d.phone { 10.5 } else { 3.5 };
        let mut face = vec![Shape::Glyph { at: rect(inner.x - left, inner.y - 2.0, 40.0, 40.0), glyph: icon, color: Color::Ink }];
        // A long message gets a second line where there is room.
        let lines = (self.measure)(state, Style::Text, inner.w).1.ceil().min(if at.h > 200.0 { 60.0 } else { 40.0 });
        face.push(text(rect(inner.x, bottom - lines, inner.w, lines), state, Style::Text, Color::Second, Align::Left));
        face.push(text(rect(inner.x, bottom - lines - 28.0, inner.w, 28.0), &d.name, Style::Name, Color::Ink, Align::Left));
        let part = if over { 1.0 } else { self.page.filled.get(&d.id).copied().unwrap_or(0.0) };
        if let Some(m) = d.moving {
            let percent = format!("{}%", (m.part * 100.0) as u32);
            face.push(text(rect(inner.x + 40.0, inner.y - 6.0, inner.w - 40.0, 48.0), &percent, Style::Percent, Color::Ink, Align::Right));
        }
        self.out.hits.push((at, choose.clone()));
        if let Some((label, act)) = action {
            let b = rect(inner.x, inner.bottom() - 34.0, self.button_width(label), 34.0);
            let color = if self.hovered(&act) { Color::Ink } else { Color::Edge };
            face.push(Shape::Edge { at: b, radius: 17.0, width: 1.0, color, dashed: false });
            face.push(text(b, label, Style::Strong, Color::Ink, Align::Center));
            self.out.hits.push((b, act));
        }
        if d.moving.is_none() && !self.page.dragging {
            let act = Act::Disconnect(d.id.clone());
            let x = rect(at.x + at.w - 42.0, at.y + 8.0, 34.0, 34.0);
            let color = if self.hovered(&act) { Color::Ink } else { Color::Second };
            face.push(Shape::Glyph { at: x.inset(11.5), glyph: Glyph::Close, color });
            self.out.hits.push((x, act));
        }
        let hover = self.hovered(&choose) && d.moving.is_none();
        self.out.shapes.push(Shape::Square { at, part, hover, dashed: !d.online, face });
    }

    // ---- Pairing
    fn pairing(&mut self, view: &View) {
        let Some(p) = &view.pairing else { return };
        let (side, w) = (self.side, self.w);
        let mut top = self.head("Pair a device", !view.devices.is_empty());
        let wide = w >= 580.0;
        let scan = if wide { (w * 0.34).clamp(190.0, 260.0) } else { (w - 2.0 * side).min(220.0) };
        let digits = p.code.as_deref().map(|c| format!("{} {}", &c[..3], &c[3..])).unwrap_or("––– –––".into());
        if let Some(files) = &view.pending {
            let text = format!("{files}. Pair a device to send.");
            top = self.paragraph(side, top, w - 2.0 * side, &text, Style::Strong, Color::Ink) + 18.0;
        }
        if view.setup.firewall == Some(false) && !view.setup.busy {
            top = self.paragraph(side, top, w - 2.0 * side, BLOCKED, Style::Strong, Color::Ink) + 10.0;
            self.button(rect(side, top, self.button_width("Try again"), 34.0), "Try again", Act::Allow);
            top += 54.0;
        }

        let mut left = top;
        if !p.qr.is_empty() {
            let room = if wide { scan } else { w - 2.0 * side };
            let y = self.paragraph(side, top, room, "Web", Style::Strong, Color::Ink);
            let y = self.paragraph(side, y + 2.0, room, "Scan it to open pcsend in a browser.", Style::Text, Color::Second);
            let at = rect(side, y + 12.0, scan, scan);
            self.out.shapes.push(Shape::Qr { at, rows: p.qr.clone() });
            left = at.bottom();
            if let (Some(link), Some(code)) = (&p.link, &p.code) {
                // The same as in the QR code, so the page enters the code by itself.
                let link = format!("{link}/#{code}");
                let copied = self.page.copied.as_ref() == Some(&link);
                let what = if copied { "Link copied" } else { "Or open this link" };
                left = self.paragraph(side, left + 10.0, room, what, Style::Text, Color::Second);
                left = self.link(side, left - 2.0, &link.clone(), Act::Copy(link));
            }
            if !wide {
                self.out.shapes.push(Shape::Fill { at: rect(side, left + 16.0, room, 1.0), radius: 0.0, color: Color::Line });
                left += 32.0;
            }
        }
        let (x, room, y) =
            if wide && !p.qr.is_empty() { (side + scan + 40.0, w - 2.0 * side - scan - 40.0, top) } else { (side, w - 2.0 * side, left) };
        let y = self.paragraph(x, y, room, "App", Style::Strong, Color::Ink);
        let mut y = self.paragraph(x, y + 2.0, room, "Open pcsend on the other device and type this there:", Style::Text, Color::Second);
        self.out.text(rect(x, y, room, 62.0), digits, Style::Code, Color::Ink);
        y += 62.0;
        let until = if p.code.is_some() { format!("New code in {}:{:02}", p.left / 60, p.left % 60) } else { "No code right now".into() };
        y = self.paragraph(x, y, room, &until, Style::Text, Color::Second);
        y = self.paragraph(x, y + 18.0, room, "Or type the other app’s code here", Style::Text, Color::Ink) + 8.0;
        y = self.slots(x, y, room, p.busy);
        let say = if p.busy { Some("Looking for the other app") } else { p.problem.as_deref() };
        if let Some(text) = say {
            y = self.paragraph(x, y + 8.0, room, text, Style::Strong, Color::Ink);
        }
        y = match self.page.by_address {
            false => self.link(x, y + 4.0, "Can’t find the other app?", Act::ByAddress),
            true => self.address(x, y + 10.0, room),
        };
        self.icon(self.gear(), Glyph::Gear, 20.0, Act::Settings);
        self.out.height = y.max(left) + 18.0;
    }

    /// Six boxes, one for each digit.
    fn slots(&mut self, x: f32, y: f32, room: f32, busy: bool) -> f32 {
        let gap = 6.0;
        let w = ((room - 6.0 * gap - 4.0) / 6.0).min(44.0);
        let typing = self.page.focus == Some(Act::Code) && !busy;
        let mut left = x;
        for i in 0..6 {
            let at = rect(left, y, w, 48.0);
            let next = typing && i == self.page.typed.len();
            let (width, color) = if next { (2.0, Color::Ink) } else { (1.0, Color::Edge) };
            self.out.shapes.push(Shape::Edge { at, radius: 8.0, width, color, dashed: false });
            if let Some(d) = self.page.typed.get(i..i + 1) {
                self.out.shapes.push(text(at, d, Style::Digit, if busy { Color::Second } else { Color::Ink }, Align::Center));
            }
            left += w + gap + if i == 2 { gap + 4.0 } else { 0.0 };
        }
        self.out.hits.push((rect(x, y, left - x - gap, 48.0), Act::Code));
        y + 48.0
    }

    fn address(&mut self, x: f32, y: f32, room: f32) -> f32 {
        let y = self.paragraph(x, y, room, "Address of the other device, such as 192.168.1.20", Style::Text, Color::Second) + 6.0;
        let at = rect(x, y, room.min(260.0), 38.0);
        let on = self.page.focus == Some(Act::Address);
        let (width, color) = if on { (2.0, Color::Ink) } else { (1.0, Color::Edge) };
        self.out.shapes.push(Shape::Edge { at, radius: 8.0, width, color, dashed: false });
        self.out.text(rect(at.x + 12.0, at.y, at.w - 24.0, at.h), self.page.address.clone(), Style::Text, Color::Ink);
        if on {
            let end = at.x + 12.0 + self.width(&self.page.address, Style::Text) + 1.0;
            self.out.shapes.push(Shape::Fill { at: rect(end, at.y + 10.0, 1.0, 18.0), radius: 0.0, color: Color::Ink });
        }
        self.out.hits.push((at, Act::Address));
        self.paragraph(x, at.bottom() + 6.0, room, "Then type the code above.", Style::Text, Color::Second)
    }

    // ---- Settings
    fn settings(&mut self, view: &View) {
        let s = &view.setup;
        let mut y = self.head("Settings", true);
        let row = |m: &mut Self, y: f32, first: bool, name: &str, about: &str, end: f32| -> (f32, f32) {
            let (side, w) = (m.side, m.w);
            if !first {
                m.out.shapes.push(Shape::Fill { at: rect(side, y, w - 2.0 * side, 1.0), radius: 0.0, color: Color::Line });
            }
            let room = w - 2.0 * side - end - 20.0;
            let next = m.paragraph(side, y + 14.0, room, name, Style::Strong, Color::Ink);
            let next = m.paragraph(side, next + 1.0, room, about, Style::Text, Color::Second) + 14.0;
            (next, (y + next) / 2.0)
        };
        let change = self.button_width("Change");
        let end = self.w - self.side;
        let (next, middle) = row(self, y, true, "Save files to", &s.inbox.display().to_string(), change);
        self.button(rect(end - change, middle - 17.0, change, 34.0), "Change", Act::ChangeFolder);
        y = next;
        let about = match s.receive {
            true => "Paired devices can send files to this PC.",
            false => "This PC only sends. Files from other devices are refused.",
        };
        let (next, middle) = row(self, y, false, "Receive files", about, 44.0);
        self.switch(end, middle, s.receive, false, Act::Receive(!s.receive));
        y = next;
        let about = match s.tray {
            true => "Closing or minimizing the window keeps pcsend open next to the clock.",
            false => "Closing the window quits pcsend and disconnects your devices.",
        };
        let (next, middle) = row(self, y, false, "Minimize to tray", about, 44.0);
        self.switch(end, middle, s.tray, false, Act::Tray(!s.tray));
        y = next;
        let about = match s.tray {
            true => "Opens pcsend next to the clock when you sign in.",
            false => "Opens pcsend minimized when you sign in.",
        };
        let (next, middle) = row(self, y, false, "Start with Windows", about, 44.0);
        self.switch(end, middle, s.login, s.busy, Act::Login(!s.login));
        y = next;
        let (next, middle) = row(self, y, false, "Right-click menu in Explorer", "Adds Send with pcsend to files and folders.", 44.0);
        self.switch(end, middle, s.menu, s.busy, Act::Menu(!s.menu));
        y = next;
        let about = match s.shortcut {
            true => "Copy files in Explorer, press Ctrl+Alt+S in any app, then choose a device.",
            false => "Another program already uses Ctrl+Alt+S, so it doesn’t work now.",
        };
        y = row(self, y, false, "Shortcut", about, 0.0).0;
        if s.old_login {
            let remove = self.button_width("Remove");
            let (next, middle) = row(self, y, false, "An older pcsend starts at login", "This version doesn’t need that.", remove);
            self.button(rect(end - remove, middle - 17.0, remove, 34.0), "Remove", Act::ForgetLogin);
            y = next;
        }
        for text in &s.warnings {
            y = self.paragraph(self.side, y + 10.0, self.w - 2.0 * self.side, text, Style::Strong, Color::Ink);
        }
        if let Some((text, true)) = &view.notice {
            y = self.paragraph(self.side, y + 10.0, self.w - 2.0 * self.side, text, Style::Strong, Color::Ink);
        }
        self.out.height = y + 18.0;
    }

    fn switch(&mut self, end: f32, middle: f32, on: bool, busy: bool, act: Act) {
        let at = rect(end - 44.0, middle - 12.0, 44.0, 24.0);
        if on {
            let color = if busy { Color::Edge } else { Color::Ink };
            self.out.shapes.push(Shape::Fill { at, radius: 12.0, color });
            self.out.shapes.push(Shape::Fill { at: rect(at.x + 25.0, at.y + 5.0, 14.0, 14.0), radius: 7.0, color: Color::Paper });
        } else {
            self.out.shapes.push(Shape::Edge { at, radius: 12.0, width: 1.5, color: Color::Edge, dashed: false });
            self.out.shapes.push(Shape::Fill { at: rect(at.x + 5.0, at.y + 5.0, 14.0, 14.0), radius: 7.0, color: Color::Edge });
        }
        if !busy {
            self.out.hits.push((at, act));
        }
    }
}

impl Page {
    pub fn layout(&self, view: &View, w: f32, h: f32, measure: Measure) -> Layout {
        let side = if w < 420.0 { 16.0 } else { 24.0 };
        let mut m = Maker { page: self, measure, out: Layout::default(), side, w, h };
        if self.settings {
            m.settings(view);
        } else if view.pairing.is_some() {
            m.pairing(view);
        } else {
            m.home(view);
        }
        let mut out = m.out;
        let scroll = self.scroll.min(out.height - h).max(0.0);
        out.hits.iter_mut().for_each(|(r, _)| r.y -= scroll);
        out
    }

    /// The next thing with the Tab key.
    pub fn step(&mut self, l: &Layout, back: bool) {
        if l.hits.is_empty() {
            return;
        }
        let n = l.hits.len();
        let now = l.hits.iter().position(|(_, a)| self.focus.as_ref() == Some(a));
        let next = match (now, back) {
            (None, false) => 0,
            (None, true) => n - 1,
            (Some(i), false) => (i + 1) % n,
            (Some(i), true) => (i + n - 1) % n,
        };
        self.focus = Some(l.hits[next].1.clone());
        self.keyboard = true;
    }

    /// What is typed on the pairing page. Returns the code when it is complete.
    pub fn typing(&mut self, text: &str) -> Option<String> {
        if self.focus == Some(Act::Address) {
            let more = text.chars().filter(|c| c.is_ascii_hexdigit() || ".:".contains(*c));
            self.address.extend(more);
            self.address.truncate(45);
            return None;
        }
        self.focus = Some(Act::Code);
        self.typed.extend(text.chars().filter(char::is_ascii_digit));
        self.typed.truncate(6);
        (self.typed.len() == 6).then(|| self.typed.clone())
    }

    pub fn erase(&mut self) {
        if self.focus == Some(Act::Address) {
            self.address.pop()
        } else {
            self.typed.pop()
        };
    }

    /// Moves the squares closer to where they should be. True if one is still on its way.
    pub fn fill(&mut self, view: &View, seconds: f32, animate: bool) -> bool {
        self.filled.retain(|id, _| view.devices.iter().any(|d| d.id == *id));
        let mut more = false;
        for d in &view.devices {
            let goal = d.moving.map_or(0.0, |m| m.part);
            let now = self.filled.entry(d.id.clone()).or_insert(0.0);
            let step = if animate { 1.0 - (-seconds / 0.07).exp() } else { 1.0 };
            *now += (goal - *now) * step;
            if (goal - *now).abs() < 0.001 {
                *now = goal;
            } else {
                more = true;
            }
        }
        more
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::core::{Moving, Pairing, Setup};

    pub fn device(id: &str, name: &str, state: &str) -> Device {
        Device { id: id.into(), name: name.into(), phone: name == "iPhone", state: state.into(), online: true, moving: None, retry: false }
    }

    pub fn home(devices: Vec<Device>) -> View {
        let setup = Setup {
            inbox: r"C:\Users\you\Downloads".into(),
            firewall: Some(true),
            receive: true,
            menu: true,
            shortcut: true,
            ..Setup::default()
        };
        View { devices, setup, ..View::default() }
    }

    pub fn pairing() -> View {
        let p = Pairing {
            code: Some("482913".into()),
            left: 119,
            link: Some("192.168.1.20:47812".into()),
            qr: pcsend::phone::qr("192.168.1.20:47812", "482913"),
            ..Pairing::default()
        };
        View { pairing: Some(p), ..home(vec![]) }
    }

    /// About as wide as real letters.
    fn measure(text: &str, style: Style, max: f32) -> (f32, f32) {
        let size = match style {
            Style::Title => 24.0,
            Style::Code | Style::Percent => 48.0,
            Style::Name | Style::Digit => 20.0,
            _ => 14.0,
        };
        let w = text.chars().count() as f32 * size * 0.55;
        (w.min(max), (w / max).ceil().max(1.0) * size * 1.4)
    }

    fn many() -> Vec<View> {
        let mut sending = device("a", "laptop", "Sending, 112 MB/s, 3 s left");
        sending.moving = Some(Moving { part: 0.4, can_stop: true });
        let mut failed = device("b", "a very long computer name", "The connection was lost while sending the files to it");
        failed.retry = true;
        let two = home(vec![sending.clone(), device("phone:iPhone", "iPhone", "Connected")]);
        let five = home(vec![sending, failed, device("c", "c", "x"), device("d", "d", "x"), device("e", "e", "x")]);
        vec![pairing(), two, five]
    }

    #[test]
    fn everything_fits_beside_each_other_at_every_size() {
        for view in many() {
            for settings in [false, true] {
                for (w, h) in [(340.0, 400.0), (420.0, 700.0), (680.0, 500.0), (1000.0, 600.0), (2000.0, 1200.0)] {
                    let page = Page { settings, by_address: true, ..Page::default() };
                    let l = page.layout(&view, w, h, &measure);
                    for (r, a) in &l.hits {
                        assert!(r.x >= 0.0 && r.x + r.w <= w + 0.5 && r.w >= 24.0 && r.h >= 24.0, "{a:?} at {w}: {r:?}");
                        assert!(r.bottom() <= l.height, "{a:?} at {w}x{h} is below the end");
                    }
                }
            }
        }
    }

    #[test]
    fn buttons_in_a_square_come_before_the_square() {
        let view = &many()[1];
        let l = Page::default().layout(view, 680.0, 500.0, &measure);
        let (r, _) = l.hits.iter().find(|(_, a)| *a == Act::Stop("a".into())).unwrap();
        assert_eq!(l.at(r.x + 5.0, r.y + 5.0), Some(&Act::Stop("a".into())));
        assert_eq!(l.device_at(r.x + 5.0, r.y + 5.0), Some("a"));
        assert_eq!(l.at(1.0, 1.0), None);
    }

    #[test]
    fn tab_reaches_everything_and_starts_again() {
        let view = &many()[2];
        let mut p = Page::default();
        let l = p.layout(view, 680.0, 500.0, &measure);
        let mut seen = vec![];
        for _ in 0..l.hits.len() {
            p.step(&l, false);
            seen.push(p.focus.clone().unwrap());
        }
        assert!(l.hits.iter().all(|(_, a)| seen.contains(a)));
        p.step(&l, false);
        assert_eq!(p.focus, Some(seen[0].clone()));
        p.step(&l, true);
        assert_eq!(p.focus.as_ref(), seen.last());
    }

    #[test]
    fn the_link_has_the_code_in_it() {
        let l = Page::default().layout(&pairing(), 680.0, 460.0, &measure);
        assert!(l.hits.iter().any(|(_, a)| *a == Act::Copy("192.168.1.20:47812/#482913".into())));
    }

    #[test]
    fn settings_open_from_the_pairing_page_too() {
        let mut p = Page::default();
        for w in [340.0, 680.0] {
            let l = p.layout(&pairing(), w, 500.0, &measure);
            assert_eq!(l.at(w - 30.0, 36.0), Some(&Act::Settings));
        }
        p.settings = true;
        let l = p.layout(&pairing(), 680.0, 500.0, &measure);
        // Both are off until someone turns them on.
        for act in [Act::Back, Act::Tray(true), Act::Login(true)] {
            assert!(l.hits.iter().any(|(_, a)| *a == act), "{act:?}");
        }
    }

    #[test]
    fn only_digits_go_into_the_code() {
        let mut p = Page::default();
        assert_eq!(p.typing("48a-2 "), None);
        p.erase();
        assert_eq!(p.typed, "48");
        assert_eq!(p.typing("29135").as_deref(), Some("482913"));
        p.focus = Some(Act::Address);
        p.typing("192.168.1.20 x");
        assert_eq!((p.address.as_str(), p.typed.as_str()), ("192.168.1.20", "482913"));
    }

    #[test]
    fn squares_fill_and_empty() {
        let mut view = many().remove(1);
        let mut p = Page::default();
        assert!(p.fill(&view, 0.016, true) && p.filled["a"] > 0.0 && p.filled["a"] < 0.4);
        while p.fill(&view, 0.016, true) {}
        assert_eq!(p.filled["a"], 0.4);
        view.devices[0].moving = None;
        assert!(!p.fill(&view, 0.016, false));
        assert_eq!(p.filled["a"], 0.0);
        view.devices.clear();
        p.fill(&view, 0.016, true);
        assert!(p.filled.is_empty());
    }
}
