//! Draws the page with Direct2D, and its text with DirectWrite.

use crate::page::{Align, Color, Glyph, Layout, Page, Rect, Shape, Style, rect};
use std::collections::HashMap;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows_core::{HSTRING, Interface, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

const STYLES: [Style; 7] = [Style::Title, Style::Strong, Style::Text, Style::Name, Style::Percent, Style::Code, Style::Digit];

/// The colors of the page.
#[derive(Clone, Copy, PartialEq)]
pub enum Theme {
    Light,
    Dark,
    /// Background, text and highlight that the person chose in Windows for high contrast.
    Contrast([u32; 3]),
}

fn rgb(c: u32, a: f32) -> D2D1_COLOR_F {
    let part = |shift: u32| ((c >> shift) & 0xff) as f32 / 255.0;
    // Windows keeps red in the lowest byte.
    D2D1_COLOR_F { r: part(0), g: part(8), b: part(16), a }
}

impl Theme {
    /// `swap` is for what is drawn over ink.
    fn color(self, c: Color, swap: bool) -> D2D1_COLOR_F {
        let (paper, ink, sure) = match self {
            Theme::Light => (0xffffff, 0, false),
            Theme::Dark => (0, 0xffffff, false),
            Theme::Contrast([paper, ink, _]) => (paper, ink, true),
        };
        let (paper, ink) = if swap { (ink, paper) } else { (paper, ink) };
        let soft = |light: f32, dark: f32| {
            rgb(
                ink,
                if sure {
                    1.0
                } else if ink == 0 {
                    light
                } else {
                    dark
                },
            )
        };
        match c {
            Color::Ink => rgb(ink, 1.0),
            Color::Paper => rgb(paper, 1.0),
            Color::Second => soft(0.62, 0.66),
            Color::Edge => soft(0.46, 0.5),
            Color::Line => soft(0.12, 0.18),
            Color::Fill => rgb(ink, if ink == 0 { 0.055 } else { 0.12 }),
            Color::Hover => rgb(ink, if ink == 0 { 0.12 } else { 0.2 }),
            Color::Black => rgb(0, 1.0),
            Color::White => rgb(0xffffff, 1.0),
        }
    }
}

pub struct Kit {
    pub factory: ID2D1Factory,
    write: IDWriteFactory,
    formats: HashMap<(u8, u8), IDWriteTextFormat>,
    round: ID2D1StrokeStyle,
    dashed: ID2D1StrokeStyle,
}

fn area(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r.x, top: r.y, right: r.x + r.w, bottom: r.y + r.h }
}

fn rounded(r: Rect, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: area(r), radiusX: radius, radiusY: radius }
}

impl Kit {
    pub fn new() -> Result<Kit> {
        // SAFETY: plain calls that create objects. Everything they point to lives through the call.
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let write: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let mut fonts = None;
            write.GetSystemFontCollection(&mut fonts, false)?;
            // Windows 10 does not have the newer one.
            let has = |name: &HSTRING| {
                let (mut i, mut there) = (0, Default::default());
                fonts
                    .as_ref()
                    .is_some_and(|f: &IDWriteFontCollection| f.FindFamilyName(name, &mut i, &mut there).is_ok() && there.as_bool())
            };
            let pick = |new: &str| Some(HSTRING::from(new)).filter(|n| has(n)).unwrap_or(HSTRING::from("Segoe UI"));
            let (display, small) = (pick("Segoe UI Variable Display"), pick("Segoe UI Variable Text"));
            let mut formats = HashMap::new();
            for style in STYLES {
                let (font, size, weight) = match style {
                    Style::Title => (&display, 24.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
                    Style::Strong => (&small, 14.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
                    Style::Text => (&small, 14.0, DWRITE_FONT_WEIGHT_NORMAL),
                    Style::Name => (&display, 20.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
                    Style::Percent => (&display, 40.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
                    Style::Code => (&display, 48.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
                    Style::Digit => (&display, 20.0, DWRITE_FONT_WEIGHT_SEMI_BOLD),
                };
                for align in [Align::Left, Align::Center, Align::Right] {
                    let f =
                        write.CreateTextFormat(font, None, weight, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, size, w!(""))?;
                    f.SetTextAlignment(match align {
                        Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                        Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                        Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
                    })?;
                    f.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                    if matches!(style, Style::Strong | Style::Text) {
                        // A long name or path breaks anywhere instead of being cut off.
                        f.SetWordWrapping(DWRITE_WORD_WRAPPING_EMERGENCY_BREAK)?;
                    } else {
                        f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                        let dots = write.CreateEllipsisTrimmingSign(&f)?;
                        f.SetTrimming(
                            &DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() },
                            &dots,
                        )?;
                    }
                    formats.insert((style as u8, align as u8), f);
                }
            }
            let stroke = |dash| {
                let p = D2D1_STROKE_STYLE_PROPERTIES {
                    startCap: D2D1_CAP_STYLE_ROUND,
                    endCap: D2D1_CAP_STYLE_ROUND,
                    dashCap: D2D1_CAP_STYLE_ROUND,
                    lineJoin: D2D1_LINE_JOIN_ROUND,
                    miterLimit: 1.0,
                    dashStyle: dash,
                    dashOffset: 0.0,
                };
                factory.CreateStrokeStyle(&p, None)
            };
            let (round, dashed) = (stroke(D2D1_DASH_STYLE_SOLID)?, stroke(D2D1_DASH_STYLE_DASH)?);
            Ok(Kit { factory, write, formats, round, dashed })
        }
    }

    pub fn measure(&self, text: &str, style: Style, max: f32) -> (f32, f32) {
        let text: Vec<u16> = text.encode_utf16().collect();
        let mut m = DWRITE_TEXT_METRICS::default();
        // SAFETY: the text and the result outlive the calls.
        let done = unsafe {
            self.write
                .CreateTextLayout(&text, &self.formats[&(style as u8, Align::Left as u8)], max.clamp(1.0, 1e5), 1e5)
                .and_then(|l| l.GetMetrics(&mut m))
        };
        if done.is_ok() { (m.widthIncludingTrailingWhitespace, m.height) } else { (0.0, 0.0) }
    }

    /// Draws the whole page. `scale` is how many dots one of its pixels has.
    pub fn draw(&self, to: &ID2D1RenderTarget, l: &Layout, page: &Page, theme: Theme, scale: f32, height: f32) -> Result<()> {
        // SAFETY: the target is only used between BeginDraw and EndDraw, on the thread that made it.
        unsafe {
            let brush = to.CreateSolidColorBrush(&theme.color(Color::Ink, false), None)?;
            let pen = Pen { kit: self, to, brush, theme };
            to.BeginDraw();
            to.SetTransform(&Matrix3x2::scale(scale, scale));
            to.Clear(Some(&theme.color(Color::Paper, false)));
            let scroll = page.scroll.min(l.height - height).max(0.0);
            to.SetTransform(&(Matrix3x2::translation(0.0, -scroll) * Matrix3x2::scale(scale, scale)));
            for s in &l.shapes {
                pen.shape(s, false);
            }
            to.SetTransform(&Matrix3x2::scale(scale, scale));
            if let Some((r, act)) = l.hits.iter().find(|(_, a)| page.keyboard && page.focus.as_ref() == Some(a)) {
                let radius = if matches!(act, crate::page::Act::Choose(_)) { 14.0 } else { (r.h / 2.0 + 3.0).min(20.0) };
                let at = r.inset(-3.0);
                pen.edge(at, radius, 2.0, Color::Ink, false, false);
            }
            if l.height > height + 1.0 {
                let w = to.GetSize().width / scale;
                let long = (height / l.height * height).max(30.0);
                let y = scroll / (l.height - height) * (height - long - 6.0) + 3.0;
                pen.fill(rect(w - 7.0, y, 4.0, long), 2.0, Color::Edge, false);
            }
            to.EndDraw(None, None)
        }
    }
}

struct Pen<'a> {
    kit: &'a Kit,
    to: &'a ID2D1RenderTarget,
    brush: ID2D1SolidColorBrush,
    theme: Theme,
}

/// SAFETY of all: only called while drawing, and everything given to Direct2D outlives the call.
impl Pen<'_> {
    unsafe fn ink(&self, c: Color, swap: bool) -> &ID2D1SolidColorBrush {
        unsafe { self.brush.SetColor(&self.theme.color(c, swap)) };
        &self.brush
    }

    unsafe fn fill(&self, at: Rect, radius: f32, color: Color, swap: bool) {
        unsafe {
            let brush = self.ink(color, swap);
            if radius > 0.0 {
                self.to.FillRoundedRectangle(&rounded(at, radius), brush);
            } else {
                self.to.FillRectangle(&area(at), brush);
            }
        }
    }

    unsafe fn edge(&self, at: Rect, radius: f32, width: f32, color: Color, dashed: bool, swap: bool) {
        let style = if dashed { &self.kit.dashed } else { &self.kit.round };
        // The line goes inside, so it takes no extra room.
        let at = rounded(at.inset(width / 2.0), radius - width / 2.0);
        unsafe { self.to.DrawRoundedRectangle(&at, self.ink(color, swap), width, style) };
    }

    unsafe fn shape(&self, s: &Shape, swap: bool) {
        unsafe {
            match s {
                Shape::Fill { at, radius, color } => self.fill(*at, *radius, *color, swap),
                Shape::Edge { at, radius, width, color, dashed } => self.edge(*at, *radius, *width, *color, *dashed, swap),
                Shape::Text { at, text, style, color, align, line } => {
                    let text: Vec<u16> = text.encode_utf16().collect();
                    let format = &self.kit.formats[&(*style as u8, *align as u8)];
                    let Ok(l) = self.kit.write.CreateTextLayout(&text, format, at.w, at.h) else { return };
                    if *line {
                        let _ = l.SetUnderline(true, DWRITE_TEXT_RANGE { startPosition: 0, length: text.len() as u32 });
                    }
                    self.to.DrawTextLayout(Vector2::new(at.x, at.y), &l, self.ink(*color, swap), D2D1_DRAW_TEXT_OPTIONS_CLIP);
                }
                Shape::Glyph { at, glyph, color } => self.glyph(*at, *glyph, *color, swap),
                Shape::Qr { at, rows } => self.qr(*at, rows),
                Shape::Square { at, part, hover, dashed, face } => {
                    self.fill(*at, 12.0, Color::Paper, false);
                    if *hover {
                        self.fill(*at, 12.0, Color::Fill, false);
                    }
                    let (empty, full) = (at.h * (1.0 - part), at.h * part);
                    self.within(rect(at.x, at.y, at.w, empty), || face.iter().for_each(|s| self.shape(s, false)));
                    self.within(rect(at.x, at.y + empty, at.w, full), || {
                        self.fill(*at, 12.0, Color::Ink, false);
                        face.iter().for_each(|s| self.shape(s, true));
                    });
                    self.edge(*at, 12.0, 1.5, Color::Ink, *dashed, false);
                }
            }
        }
    }

    unsafe fn within(&self, at: Rect, draw: impl Fn()) {
        if at.h <= 0.0 {
            return;
        }
        unsafe {
            self.to.PushAxisAlignedClip(&area(at), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            draw();
            self.to.PopAxisAlignedClip();
        }
    }

    unsafe fn glyph(&self, at: Rect, glyph: Glyph, color: Color, swap: bool) {
        unsafe {
            // Each one is drawn on its own small grid.
            let (grid, width) = match glyph {
                Glyph::Phone | Glyph::Pc => (32.0, 1.5),
                Glyph::Gear => (18.0, 1.4),
                _ => (18.0, 1.75),
            };
            let k = at.w / grid;
            let brush = self.ink(color, swap);
            let p = |x: f32, y: f32| Vector2::new(at.x + x * k, at.y + y * k);
            let line = |a: (f32, f32), b: (f32, f32)| self.to.DrawLine(p(a.0, a.1), p(b.0, b.1), brush, width, &self.kit.round);
            let frame = |x: f32, y: f32, w: f32, h: f32, r: f32| {
                let at = rect(at.x + x * k, at.y + y * k, w * k, h * k);
                self.to.DrawRoundedRectangle(&rounded(at, r * k), brush, width, &self.kit.round);
            };
            match glyph {
                Glyph::Phone => {
                    frame(9.0, 3.0, 14.0, 26.0, 3.0);
                    line((14.5, 25.5), (17.5, 25.5));
                }
                Glyph::Pc => {
                    frame(3.5, 5.0, 25.0, 17.0, 1.5);
                    line((16.0, 22.0), (16.0, 27.0));
                    line((10.5, 27.0), (21.5, 27.0));
                }
                Glyph::Plus => {
                    line((9.0, 2.0), (9.0, 16.0));
                    line((2.0, 9.0), (16.0, 9.0));
                }
                Glyph::Close => {
                    line((2.0, 2.0), (16.0, 16.0));
                    line((16.0, 2.0), (2.0, 16.0));
                }
                Glyph::Back => {
                    line((11.5, 3.0), (5.5, 9.0));
                    line((5.5, 9.0), (11.5, 15.0));
                }
                Glyph::Gear => {
                    let on = |degrees: f32, r: f32| {
                        let (sin, cos) = degrees.to_radians().sin_cos();
                        (9.0 + r * cos, 9.0 + r * sin)
                    };
                    for tooth in 0..8 {
                        let a = tooth as f32 * 45.0;
                        let edge = [on(a - 13.0, 5.9), on(a - 9.0, 8.0), on(a + 9.0, 8.0), on(a + 13.0, 5.9), on(a + 32.0, 5.9)];
                        edge.windows(2).for_each(|p| line(p[0], p[1]));
                    }
                    let hole = D2D1_ELLIPSE { point: p(9.0, 9.0), radiusX: 2.6 * k, radiusY: 2.6 * k };
                    self.to.DrawEllipse(&hole, brush, width, &self.kit.round);
                }
            }
        }
    }

    unsafe fn qr(&self, at: Rect, rows: &[String]) {
        unsafe {
            self.fill(at, 12.0, Color::White, false);
            self.edge(at, 12.0, 1.5, Color::Black, false, false);
            let n = rows.first().map_or(1, |r| r.chars().count()) as f32;
            let inner = at.inset(6.0);
            let dot = inner.w / n;
            // Without soft edges there are no thin lines between the dots.
            self.to.SetAntialiasMode(D2D1_ANTIALIAS_MODE_ALIASED);
            for (y, row) in rows.iter().enumerate() {
                for (x, c) in row.chars().enumerate() {
                    let (top, bottom) = (matches!(c, '█' | '▀'), matches!(c, '█' | '▄'));
                    for (on, y) in [(top, 2 * y), (bottom, 2 * y + 1)] {
                        if on {
                            self.fill(rect(inner.x + x as f32 * dot, inner.y + y as f32 * dot, dot, dot), 0.0, Color::Black, false);
                        }
                    }
                }
            }
            self.to.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }
    }
}

/// A target of the window, which also draws like any other target.
pub fn plain(t: &ID2D1HwndRenderTarget) -> Result<ID2D1RenderTarget> {
    t.cast()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{Moving, View};
    use crate::page::tests::{device, home, pairing};
    use crate::page::{Act, Page};
    use windows::Win32::Foundation::GENERIC_WRITE;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    fn picture(
        kit: &Kit,
        view: &View,
        page: &Page,
        theme: Theme,
        (w, h): (u32, u32),
        scale: f32,
        file: &std::path::Path,
    ) -> Result<Vec<u8>> {
        // SAFETY: plain COM calls. The buffer has the size that the picture needs.
        unsafe {
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let (pw, ph) = ((w as f32 * scale) as u32, (h as f32 * scale) as u32);
            let map = wic.CreateBitmap(pw, ph, &GUID_WICPixelFormat32bppPBGRA, WICBitmapCacheOnLoad)?;
            let format = D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED };
            let how = D2D1_RENDER_TARGET_PROPERTIES { pixelFormat: format, dpiX: 96.0, dpiY: 96.0, ..Default::default() };
            let to = kit.factory.CreateWicBitmapRenderTarget(&map, &how)?;
            let l = page.layout(view, w as f32, h as f32, &|t, s, m| kit.measure(t, s, m));
            kit.draw(&to, &l, page, theme, scale, h as f32)?;
            let stream = wic.CreateStream()?;
            stream.InitializeFromFilename(&HSTRING::from(file), GENERIC_WRITE.0)?;
            let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.unwrap();
            frame.Initialize(None)?;
            frame.SetSize(pw, ph)?;
            frame.WriteSource(&map, std::ptr::null())?;
            frame.Commit()?;
            encoder.Commit()?;
            let mut dots = vec![0u8; (pw * ph * 4) as usize];
            map.CopyPixels(std::ptr::null(), pw * 4, &mut dots)?;
            Ok(dots)
        }
    }

    /// Set PCSEND_PICTURES to a folder to look at them.
    #[test]
    fn every_page_can_be_drawn() {
        // SAFETY: called once on this thread.
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let temp = tempfile::tempdir().unwrap();
        let dir = std::env::var_os("PCSEND_PICTURES").map_or(temp.path().to_path_buf(), Into::into);
        let kit = Kit::new().unwrap();
        let mut sending = device("a", "laptop", "Sending, 112 MB/s, 3 s left");
        sending.moving = Some(Moving { part: 0.52, can_stop: true });
        let two = home(vec![device("phone:iPhone", "iPhone", "Connected"), sending.clone()]);
        let mut failed = device("b", "a-very-long-computer-name", "The connection was lost. Check the network");
        (failed.retry, failed.online) = (true, false);
        let mut four = home(vec![
            device("phone:iPhone", "iPhone", "2 files to save on the phone"),
            sending,
            failed,
            device("d", "office-pc", "Connected, Tailscale"),
        ]);
        four.pending = Some("holiday photos and 2 more".into());
        let mut filled = Page::default();
        filled.fill(&two, 1.0, false);
        let mut dragging = Page { dragging: true, target: Some("phone:iPhone".into()), ..Page::default() };
        dragging.filled = filled.filled.clone();
        let one = home(vec![device("a", "laptop", "Connected, local network")]);
        let typing = Page {
            copied: Some("192.168.1.20:47812/#482913".into()),
            by_address: true,
            typed: "48".into(),
            focus: Some(Act::Code),
            address: "192.168.1.30".into(),
            ..Page::default()
        };
        let keys = Page { focus: Some(Act::Choose("a".into())), keyboard: true, ..Page::default() };
        let settings = Page { settings: true, ..Page::default() };
        let mut only = one.clone();
        only.setup.receive = false;
        (only.setup.tray, only.setup.login) = (true, true);
        let contrast = Theme::Contrast([0, 0x00ffff, 0xffff00]);
        type One<'a> = (&'a str, &'a View, &'a Page, Theme, (u32, u32), f32);
        let start = pairing();
        let mut blocked = pairing();
        (blocked.setup.firewall, blocked.pending) = (Some(false), Some("notes.md".into()));
        let plain = Page::default();
        let all: [One; 16] = [
            ("two", &two, &filled, Theme::Light, (680, 510), 1.0),
            ("large", &two, &filled, Theme::Light, (680, 460), 3.0),
            ("two-dark", &two, &filled, Theme::Dark, (680, 500), 1.5),
            ("four", &four, &filled, Theme::Light, (680, 500), 1.0),
            ("four-narrow", &four, &filled, Theme::Light, (340, 700), 1.0),
            ("drag", &two, &dragging, Theme::Light, (680, 500), 1.0),
            ("one-keyboard", &one, &keys, Theme::Light, (680, 500), 1.0),
            ("pair", &start, &plain, Theme::Light, (680, 510), 1.0),
            ("pair-help-dark", &start, &typing, Theme::Dark, (680, 560), 1.0),
            ("pair-narrow", &start, &typing, Theme::Light, (340, 800), 1.0),
            ("settings", &one, &settings, Theme::Light, (680, 510), 1.0),
            ("settings-narrow", &start, &settings, Theme::Light, (340, 640), 1.0),
            ("only-sending", &only, &plain, Theme::Light, (680, 510), 1.0),
            ("settings-off", &only, &settings, Theme::Dark, (680, 510), 1.0),
            ("blocked", &blocked, &plain, Theme::Light, (680, 540), 1.0),
            ("contrast", &two, &filled, contrast, (680, 500), 1.0),
        ];
        for (name, view, page, theme, size, scale) in all {
            let dots =
                picture(&kit, view, page, theme, size, scale, &dir.join(format!("{name}.png"))).unwrap_or_else(|e| panic!("{name}: {e}"));
            // Something was drawn on the background.
            assert!(dots.chunks(4).any(|d| d != &dots[..4]), "{name} is empty");
        }
    }
}
