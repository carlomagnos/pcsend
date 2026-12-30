//! The window itself: messages, mouse, keyboard, tray icon, dialogs, and dropped files.
//!
//! Windows can call `handle` again while a dialog is open, so the state is never borrowed at that time.

use crate::core::{Core, Event, View};
use crate::draw::{Kit, Theme, plain};
use crate::page::{Act, Layout, Page};
use pcsend::{login, menu, net, service};
use std::cell::RefCell;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use windows::Data::Xml::Dom::XmlDocument;
use windows::Foundation::TypedEventHandler;
use windows::UI::Notifications::{ToastActivatedEventArgs, ToastNotification, ToastNotificationManager};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Com::*;
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, SetClipboardData};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::*;
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
use windows::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows::Win32::UI::Controls::WM_MOUSELEAVE;
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_core::{BOOL, HSTRING, Interface, PCWSTR, Ref, Result, implement, w};

/// What Windows knows the notifications and the taskbar button by.
const APP_ID: &str = "carlomagnos.pcsend";
const EVENT: u32 = WM_APP + 1;
const TRAY: u32 = WM_APP + 2;
const OPEN: usize = 1;
const QUIT: usize = 2;
const HOTKEY: i32 = 1;
const SIZE: (f32, f32) = (680.0, 510.0);
const SMALLEST: (f32, f32) = (340.0, 400.0);

struct Ui {
    hwnd: HWND,
    core: Arc<Core>,
    kit: Kit,
    target: Option<ID2D1HwndRenderTarget>,
    page: Page,
    view: View,
    layout: Layout,
    scale: f32,
    theme: Theme,
    animate: bool,
    drawn: Instant,
}

thread_local! {
    static UI: RefCell<Option<Ui>> = const { RefCell::new(None) };
}
static EVENTS: Mutex<Vec<Event>> = Mutex::new(vec![]);
/// Notifications stop working when they are dropped.
static TOASTS: Mutex<Vec<ToastNotification>> = Mutex::new(vec![]);

/// Does nothing while the state is in use.
fn with<T>(f: impl FnOnce(&mut Ui) -> T) -> Option<T> {
    UI.with(|u| u.try_borrow_mut().ok().and_then(|mut u| u.as_mut().map(f)))
}

fn core() -> Option<Arc<Core>> {
    with(|u| u.core.clone())
}

fn setting(key: PCWSTR, name: PCWSTR) -> Option<u32> {
    let (mut value, mut size) = (0u32, 4u32);
    // SAFETY: the value has the size that is given.
    unsafe { RegGetValueW(HKEY_CURRENT_USER, key, name, RRF_RT_REG_DWORD, None, Some((&raw mut value).cast()), Some(&mut size)) }
        .is_ok()
        .then_some(value)
}

fn theme() -> Theme {
    let mut c = HIGHCONTRASTW { cbSize: size_of::<HIGHCONTRASTW>() as u32, ..Default::default() };
    // SAFETY: the structure has the size that is given.
    unsafe {
        let ok = SystemParametersInfoW(SPI_GETHIGHCONTRAST, c.cbSize, Some((&raw mut c).cast()), Default::default());
        if ok.is_ok() && c.dwFlags.contains(HCF_HIGHCONTRASTON) {
            return Theme::Contrast([COLOR_WINDOW, COLOR_WINDOWTEXT, COLOR_HIGHLIGHT].map(|i| GetSysColor(i)));
        }
    }
    let light = setting(w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"), w!("AppsUseLightTheme"));
    if light == Some(0) { Theme::Dark } else { Theme::Light }
}

fn animations() -> bool {
    let mut on = BOOL(1);
    // SAFETY: Windows writes one BOOL.
    let _ = unsafe { SystemParametersInfoW(SPI_GETCLIENTAREAANIMATION, 0, Some((&raw mut on).cast()), Default::default()) };
    on.as_bool()
}

/// The size of the screen's dots, and of text if the person made it larger in Windows.
fn scale(hwnd: HWND) -> f32 {
    let text = setting(w!(r"Software\Microsoft\Accessibility"), w!("TextScaleFactor")).unwrap_or(100).clamp(100, 225);
    // SAFETY: takes no pointers.
    unsafe { GetDpiForWindow(hwnd) }.max(96) as f32 / 96.0 * text as f32 / 100.0
}

impl Ui {
    fn size(&self) -> (u32, u32) {
        let mut r = RECT::default();
        // SAFETY: Windows writes one RECT.
        let _ = unsafe { GetClientRect(self.hwnd, &mut r) };
        ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32)
    }

    fn redraw(&self) {
        // SAFETY: takes no pointers.
        let _ = unsafe { InvalidateRect(Some(self.hwnd), None, false) };
    }

    /// Places everything again after something changed.
    fn arrange(&mut self) {
        let (w, h) = self.size();
        let (w, h) = (w as f32 / self.scale, h as f32 / self.scale);
        self.layout = self.page.layout(&self.view, w, h, &|t, s, m| self.kit.measure(t, s, m));
        self.page.scroll = self.page.scroll.min(self.layout.height - h).max(0.0);
        self.redraw();
    }

    fn refresh(&mut self) {
        let new = self.core.view();
        let old = std::mem::replace(&mut self.view, new);
        match (&old.pairing, &self.view.pairing) {
            (None, Some(_)) => {
                self.page.focus = Some(Act::Code);
                self.page.scroll = 0.0;
            }
            (Some(_), None) => {
                self.page.typed.clear();
                (self.page.copied, self.page.by_address, self.page.focus, self.page.scroll) = (None, false, None, 0.0);
            }
            (Some(a), Some(b)) if a.tries != b.tries => self.page.typed.clear(),
            _ => {}
        }
        // Files wait for a device, so Enter sends them to the first one.
        if self.view.pending.is_some() && old.pending.is_none() {
            self.page.settings = false;
            if let Some(d) = self.view.devices.first() {
                (self.page.focus, self.page.keyboard) = (Some(Act::Choose(d.id.clone())), true);
            }
        }
        if self.view.pending.is_none() && old.pending.is_some() {
            self.page.keyboard = false;
        }
        self.arrange();
    }

    fn paint(&mut self) {
        let now = Instant::now();
        let more = self.page.fill(&self.view, (now - self.drawn).as_secs_f32().min(0.05), self.animate);
        self.drawn = now;
        let (w, h) = self.size();
        if self.target.is_none() {
            let how = D2D1_RENDER_TARGET_PROPERTIES { dpiX: 96.0, dpiY: 96.0, ..Default::default() };
            let at =
                D2D1_HWND_RENDER_TARGET_PROPERTIES { hwnd: self.hwnd, pixelSize: D2D_SIZE_U { width: w, height: h }, ..Default::default() };
            // SAFETY: the window exists as long as this state.
            self.target = unsafe { self.kit.factory.CreateHwndRenderTarget(&how, &at) }.ok();
        }
        let Some(t) = &self.target else { return };
        self.layout = self.page.layout(&self.view, w as f32 / self.scale, h as f32 / self.scale, &|t, s, m| self.kit.measure(t, s, m));
        let done = plain(t).and_then(|t| self.kit.draw(&t, &self.layout, &self.page, self.theme, self.scale, h as f32 / self.scale));
        if done.is_err() {
            // The graphics driver was changed or restarted.
            self.target = None;
            self.redraw();
        } else if more {
            self.redraw();
        }
    }

    fn point(&self, l: LPARAM) -> (f32, f32) {
        (l.0 as i16 as f32 / self.scale, (l.0 >> 16) as i16 as f32 / self.scale)
    }

    fn hover(&mut self, act: Option<Act>) {
        if self.page.hover != act {
            self.page.hover = act;
            self.redraw();
        }
    }

    /// Scrolls so that what has the focus can be seen.
    fn reveal(&mut self) {
        let h = self.size().1 as f32 / self.scale;
        if let Some((r, _)) = self.layout.hits.iter().find(|(_, a)| self.page.focus.as_ref() == Some(a)) {
            if r.y < 8.0 {
                self.page.scroll += r.y - 8.0;
            } else if r.bottom() > h - 8.0 {
                self.page.scroll += r.bottom() - h + 8.0;
            }
        }
        self.page.scroll = self.page.scroll.max(0.0);
        self.arrange();
    }

    /// What a key does. Some things have to be done after the state is free again.
    fn key(&mut self, key: VIRTUAL_KEY, shift: bool) -> Option<Act> {
        match key {
            VK_TAB => {
                self.page.step(&self.layout, shift);
                self.reveal();
            }
            VK_RIGHT | VK_DOWN | VK_LEFT | VK_UP if self.page.settings || self.view.pairing.is_none() => {
                self.page.step(&self.layout, matches!(key, VK_LEFT | VK_UP));
                self.reveal();
            }
            VK_RETURN | VK_SPACE => {
                let act = self.page.focus.clone().filter(|f| self.layout.hits.iter().any(|(_, a)| a == f));
                return act.filter(|a| !matches!(a, Act::Code | Act::Address));
            }
            VK_ESCAPE if self.view.pending.is_some() => return Some(Act::Forget),
            VK_ESCAPE if self.page.settings || !self.view.devices.is_empty() => return Some(Act::Back),
            VK_BACK if self.typable() => {
                self.page.erase();
                self.arrange();
            }
            _ => {}
        }
        None
    }

    fn typable(&self) -> bool {
        !self.page.settings && self.view.pairing.as_ref().is_some_and(|p| !p.busy)
    }

    fn typing(&mut self, text: &str) {
        if self.typable() {
            if let Some(code) = self.page.typing(text) {
                self.core.join(code, self.page.address.clone());
            }
            self.refresh();
        }
    }
}

/// Does what was clicked. The state is free here, because dialogs let other messages through.
fn act(hwnd: HWND, act: Act) {
    let Some(c) = core() else { return };
    match &act {
        Act::Choose(id) => {
            let mut files = c.take_pending();
            if files.is_empty() && !c.view().devices.iter().any(|d| d.id == *id && d.moving.is_some()) {
                files = choose(hwnd, false);
            }
            c.send(id, files);
        }
        Act::Stop(id) => c.stop(id),
        Act::Retry(id) => c.retry(id),
        Act::Disconnect(id) => c.disconnect(id),
        Act::Pair => c.pair(),
        Act::Back => {
            if with(|u| std::mem::replace(&mut u.page.settings, false)) == Some(false) {
                c.stop_pairing();
            }
        }
        Act::Forget => drop(c.take_pending()),
        Act::ChangeFolder => choose(hwnd, true).into_iter().take(1).for_each(|f| c.save_to(f)),
        Act::Menu(on) => c.change(if *on { menu::add } else { menu::remove }),
        Act::Login(on) => c.change(if *on { login::add } else { login::remove }),
        Act::Tray(on) => {
            c.set_tray(*on);
            tray(hwnd, if c.tray() { NIM_ADD } else { NIM_DELETE });
        }
        Act::Receive(on) => c.receive(*on),
        Act::Allow => c.allow(),
        Act::ForgetLogin => c.change(service::forget_login),
        Act::Copy(link) => {
            if copy(hwnd, &format!("http://{link}")) {
                with(|u| u.page.copied = Some(link.clone()));
            }
        }
        Act::Settings | Act::Code | Act::ByAddress | Act::Address => {}
    }
    with(|u| {
        match act {
            Act::Settings => (u.page.settings, u.page.scroll) = (true, 0.0),
            Act::ByAddress => (u.page.by_address, u.page.focus) = (true, Some(Act::Address)),
            Act::Code | Act::Address => u.page.focus = Some(act),
            _ => {}
        }
        u.refresh();
    });
}

/// The normal Windows dialog, for files to send or a folder to save to.
fn choose(hwnd: HWND, folder: bool) -> Vec<PathBuf> {
    let ask = || -> Result<Vec<PathBuf>> {
        let mut all = vec![];
        // SAFETY: plain COM calls on the thread of the window. Each path is copied and then freed.
        unsafe {
            let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
            let how = if folder { FOS_PICKFOLDERS } else { FOS_ALLOWMULTISELECT | FOS_FILEMUSTEXIST };
            d.SetOptions(d.GetOptions()? | how | FOS_FORCEFILESYSTEM)?;
            d.SetTitle(if folder { w!("Save files to") } else { w!("Send files") })?;
            d.SetOkButtonLabel(if folder { w!("Save here") } else { w!("Send") })?;
            d.Show(Some(hwnd))?;
            let list = d.GetResults()?;
            for i in 0..list.GetCount()? {
                let path = list.GetItemAt(i)?.GetDisplayName(SIGDN_FILESYSPATH)?;
                all.push(std::ffi::OsString::from_wide(path.as_wide()).into());
                CoTaskMemFree(Some(path.0.cast()));
            }
        }
        Ok(all)
    };
    // Closing the dialog is an error too.
    ask().unwrap_or_default()
}

// ---- The window as a whole
fn show(hwnd: HWND) {
    if let Some(c) = core() {
        c.visible.store(true, Ordering::SeqCst);
    }
    // SAFETY: takes only window handles.
    unsafe {
        if net::no_discovery() {
            // Tests stay behind everything, and do not take the keyboard.
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(hwnd, Some(HWND_BOTTOM), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            return;
        }
        let _ = ShowWindow(hwnd, if IsIconic(hwnd).as_bool() { SW_RESTORE } else { SW_SHOW });
        let _ = SetForegroundWindow(hwnd);
    }
}

fn in_tray() -> bool {
    core().is_some_and(|c| c.tray())
}

/// Leaves only the icon next to the clock. The devices stay connected.
fn hide(hwnd: HWND) {
    if let Some(c) = core() {
        c.visible.store(false, Ordering::SeqCst);
        c.stop_pairing();
    }
    // SAFETY: takes only a window handle.
    let _ = unsafe { ShowWindow(hwnd, SW_HIDE) };
}

fn quit(hwnd: HWND) {
    if let Some(what) = core().and_then(|c| c.unfinished()) {
        let text = HSTRING::from(format!("{what}. Quit anyway?"));
        // SAFETY: the text outlives the call.
        if unsafe { MessageBoxW(Some(hwnd), &text, w!("pcsend"), MB_YESNO | MB_ICONWARNING | MB_DEFBUTTON2) } != IDYES {
            return;
        }
    }
    // SAFETY: the window belongs to this thread.
    let _ = unsafe { DestroyWindow(hwnd) };
}

fn tray(hwnd: HWND, how: NOTIFY_ICON_MESSAGE) {
    let mut n = NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: hwnd, uID: 1, ..Default::default() };
    n.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    n.uCallbackMessage = TRAY;
    for (to, c) in n.szTip.iter_mut().zip("pcsend".encode_utf16()) {
        *to = c;
    }
    // SAFETY: the structure has the size that is given, and the icon belongs to this program.
    unsafe {
        let size = GetSystemMetrics(SM_CXSMICON);
        let icon = LoadImageW(GetModuleHandleW(None).ok().map(Into::into), PCWSTR(1 as _), IMAGE_ICON, size, size, LR_SHARED);
        n.hIcon = HICON(icon.map(|i| i.0).unwrap_or_default());
        let _ = Shell_NotifyIconW(how, &n);
    }
}

fn tray_menu(hwnd: HWND) {
    // SAFETY: the menu is destroyed after it was used.
    let chosen = unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, OPEN, w!("Open pcsend"));
        let _ = AppendMenuW(m, MF_STRING, QUIT, w!("Quit and disconnect"));
        let _ = SetMenuDefaultItem(m, OPEN as u32, 0);
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        // Otherwise the menu stays open when something else is clicked.
        let _ = SetForegroundWindow(hwnd);
        let chosen = TrackPopupMenu(m, TPM_RETURNCMD | TPM_RIGHTBUTTON, p.x, p.y, None, hwnd, None);
        let _ = DestroyMenu(m);
        chosen.0 as usize
    };
    command(hwnd, chosen);
}

fn command(hwnd: HWND, what: usize) {
    match what {
        OPEN => show(hwnd),
        QUIT => quit(hwnd),
        _ => {}
    }
}

/// A Windows notification. Its button shows the item in its folder, and never opens it.
fn toast(hwnd: HWND, title: &str, text: &str, item: Option<PathBuf>) {
    if net::no_discovery() {
        return;
    }
    let safe = |t: &str| t.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
    let button = if item.is_some() { r#"<actions><action content="Show in folder" arguments="folder"/></actions>"# } else { "" };
    let xml = format!(
        r#"<toast><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual>{button}</toast>"#,
        safe(title),
        safe(text)
    );
    let window = hwnd.0 as isize;
    let make = || -> Result<()> {
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(xml))?;
        let t = ToastNotification::CreateToastNotification(&doc)?;
        t.Activated(&TypedEventHandler::new(move |_, args: Ref<windows_core::IInspectable>| {
            let button = args.as_ref().and_then(|a| a.cast::<ToastActivatedEventArgs>().ok()).and_then(|a| a.Arguments().ok());
            match &item {
                Some(item) if button.is_some_and(|b| b == "folder") => show_in_folder(item),
                _ => tell(window, Event::Show),
            }
            Ok(())
        }))?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(APP_ID))?.Show(&t)?;
        let mut all = TOASTS.lock().unwrap_or_else(|e| e.into_inner());
        if all.len() > 20 {
            all.remove(0);
        }
        all.push(t);
        Ok(())
    };
    let _ = make();
}

fn show_in_folder(item: &Path) {
    // Windows names cannot contain quotes.
    let _ = std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", item.display())).spawn();
}

/// Without a name for the app, Windows does not show its notifications.
fn name_notifications(home: &Path) {
    let icon = home.join("icon.png");
    let _ = std::fs::write(&icon, include_bytes!("../../assets/phone.png"));
    let key = format!(r"Software\Classes\AppUserModelId\{APP_ID}");
    let _ = menu::set(&key, "DisplayName", "pcsend").and_then(|_| menu::set(&key, "IconUri", &icon.display().to_string()));
}

/// Other threads leave what happened here, and wake the window.
fn tell(window: isize, e: Event) {
    EVENTS.lock().unwrap_or_else(|e| e.into_inner()).push(e);
    // SAFETY: takes no pointers. A window that is gone only makes it fail.
    let _ = unsafe { PostMessageW(Some(HWND(window as _)), EVENT, WPARAM(0), LPARAM(0)) };
}

fn events(hwnd: HWND) {
    let all = std::mem::take(&mut *EVENTS.lock().unwrap_or_else(|e| e.into_inner()));
    for e in all {
        match e {
            Event::Changed => {}
            Event::Show => show(hwnd),
            // SAFETY: takes no pointers.
            Event::Tell(text, item) if unsafe { GetForegroundWindow() } != hwnd => toast(hwnd, &text, "", item),
            Event::Tell(..) => {}
        }
    }
    with(Ui::refresh);
}

// ---- Files and text from other programs
/// SAFETY: `drop` has to be a list of files from Windows.
unsafe fn listed(drop: HDROP) -> Vec<PathBuf> {
    // SAFETY: every buffer has room for the zero at the end.
    unsafe {
        let one = |i| {
            let mut name = vec![0u16; DragQueryFileW(drop, i, None) as usize + 1];
            let n = DragQueryFileW(drop, i, Some(&mut name)) as usize;
            PathBuf::from(std::ffi::OsString::from_wide(&name[..n]))
        };
        (0..DragQueryFileW(drop, u32::MAX, None)).map(one).collect()
    }
}

/// Files that were copied in Explorer, or copied text.
fn copied(hwnd: HWND) -> (Vec<PathBuf>, String) {
    let (mut files, mut text) = (vec![], String::new());
    // SAFETY: what Windows returns is only used while the clipboard is open, and the text ends within its size.
    unsafe {
        if OpenClipboard(Some(hwnd)).is_err() {
            return (files, text);
        }
        if let Ok(h) = GetClipboardData(CF_HDROP.0.into()) {
            files = listed(HDROP(h.0));
        } else if let Ok(h) = GetClipboardData(CF_UNICODETEXT.0.into()) {
            let memory = HGLOBAL(h.0);
            let p = GlobalLock(memory) as *const u16;
            if !p.is_null() {
                // Codes and addresses are short.
                let all = std::slice::from_raw_parts(p, (GlobalSize(memory) / 2).min(200));
                text = String::from_utf16_lossy(all.split(|c| *c == 0).next().unwrap_or_default());
                let _ = GlobalUnlock(memory);
            }
        }
        let _ = CloseClipboard();
    }
    (files, text)
}

/// Copies text, so it can be pasted anywhere.
fn copy(hwnd: HWND, text: &str) -> bool {
    let text: Vec<u16> = text.encode_utf16().chain([0]).collect();
    // SAFETY: the memory has room for all of the text. It belongs to Windows after `SetClipboardData`, and is freed if that fails.
    unsafe {
        let Ok(memory) = GlobalAlloc(GMEM_MOVEABLE, size_of_val(&text[..])) else { return false };
        let to = GlobalLock(memory) as *mut u16;
        if !to.is_null() {
            to.copy_from_nonoverlapping(text.as_ptr(), text.len());
            let _ = GlobalUnlock(memory);
        }
        let mut done = false;
        // Another program can be using it for a moment.
        let open = || {
            (0..10).any(|i| {
                std::thread::sleep(std::time::Duration::from_millis(if i == 0 { 0 } else { 15 }));
                OpenClipboard(Some(hwnd)).is_ok()
            })
        };
        if !to.is_null() && open() {
            done = EmptyClipboard().is_ok() && SetClipboardData(CF_UNICODETEXT.0.into(), Some(HANDLE(memory.0))).is_ok();
            let _ = CloseClipboard();
        }
        if !done {
            let _ = GlobalFree(Some(memory));
        }
        done
    }
}

/// The shortcut was pressed, in any program.
fn shortcut(hwnd: HWND) {
    let Some(c) = core() else { return };
    let (files, _) = copied(hwnd);
    if files.is_empty() {
        c.say("Copy files in Explorer first, then press Ctrl+Alt+S", false);
    } else {
        c.take_pending();
        c.hold(files);
    }
    show(hwnd);
    with(Ui::refresh);
}

#[implement(IDropTarget)]
struct Drop {
    /// The window. Windows wants something here that every thread could use.
    hwnd: isize,
    files: AtomicBool,
}

fn file_list() -> FORMATETC {
    FORMATETC { cfFormat: CF_HDROP.0, ptd: std::ptr::null_mut(), dwAspect: DVASPECT_CONTENT.0, lindex: -1, tymed: TYMED_HGLOBAL.0 as u32 }
}

impl Drop {
    /// Fills the square under the pointer.
    fn over(&self, p: &POINTL, effect: *mut DROPEFFECT) {
        let mut at = POINT { x: p.x, y: p.y };
        // SAFETY: `at` outlives the call.
        let _ = unsafe { ScreenToClient(HWND(self.hwnd as _), &mut at) };
        let files = self.files.load(Ordering::Relaxed);
        with(|u| {
            let (x, y) = (at.x as f32 / u.scale, at.y as f32 / u.scale);
            let target = u.layout.device_at(x, y).filter(|_| files).map(str::to_string);
            if u.page.target != target || u.page.dragging != files {
                (u.page.target, u.page.dragging) = (target, files);
                u.arrange();
            }
        });
        // SAFETY: Windows gives a place for the answer.
        unsafe { *effect = if files { DROPEFFECT_COPY } else { DROPEFFECT_NONE } };
    }

    fn end(&self) -> Option<String> {
        with(|u| {
            u.page.dragging = false;
            let target = u.page.target.take();
            u.arrange();
            target
        })
        .flatten()
    }
}

impl IDropTarget_Impl for Drop_Impl {
    fn DragEnter(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        // SAFETY: the format outlives the call.
        let files = data.as_ref().is_some_and(|d| unsafe { d.QueryGetData(&file_list()) } == S_OK);
        self.files.store(files, Ordering::Relaxed);
        self.over(at, effect);
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.over(at, effect);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.end();
        Ok(())
    }

    fn Drop(&self, data: Ref<IDataObject>, _: MODIFIERKEYS_FLAGS, at: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.over(at, effect);
        let target = self.end();
        let (Some(data), Some(c)) = (data.as_ref(), core()) else { return Ok(()) };
        // SAFETY: Windows gives a list of files, which is freed after it was read.
        let files = unsafe {
            let mut got = data.GetData(&file_list())?;
            let files = listed(HDROP(got.u.hGlobal.0));
            ReleaseStgMedium(&mut got);
            files
        };
        match target {
            Some(id) => c.send(&id, files),
            // Dropped beside the devices, so they wait until one is clicked.
            None => c.hold(files),
        }
        with(Ui::refresh);
        Ok(())
    }
}

// ---- Messages
extern "system" fn handle(hwnd: HWND, m: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: Windows gives valid pointers with the messages that have them, and everything runs on the window's own thread.
    unsafe {
        match m {
            WM_PAINT => {
                let mut p = PAINTSTRUCT::default();
                BeginPaint(hwnd, &mut p);
                let _ = EndPaint(hwnd, &p);
                // After EndPaint, so it can ask for the next picture while something moves.
                with(Ui::paint);
            }
            WM_ERASEBKGND => return LRESULT(1),
            WM_SIZE => {
                // It was started minimized, and someone opened it now.
                let seen = wp.0 as u32 != SIZE_MINIMIZED && IsWindowVisible(hwnd).as_bool();
                if let Some(c) = core().filter(|_| seen) {
                    c.visible.store(true, Ordering::SeqCst);
                }
                with(|u| {
                    let (width, height) = u.size();
                    if u.target.as_ref().is_some_and(|t| t.Resize(&D2D_SIZE_U { width, height }).is_err()) {
                        u.target = None;
                    }
                    u.arrange();
                });
            }
            WM_DPICHANGED => {
                let r = &*(lp.0 as *const RECT);
                with(|u| u.scale = scale(hwnd));
                let _ = SetWindowPos(hwnd, None, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(lp.0 as *mut MINMAXINFO);
                let k = scale(hwnd);
                // A large text size must not make it larger than the screen.
                info.ptMinTrackSize = POINT {
                    x: ((SMALLEST.0 * k) as i32).min(GetSystemMetrics(SM_CXSCREEN) * 3 / 4),
                    y: ((SMALLEST.1 * k) as i32).min(GetSystemMetrics(SM_CYSCREEN) * 3 / 4),
                };
            }
            WM_SETTINGCHANGE | WM_SYSCOLORCHANGE | WM_THEMECHANGED => {
                with(|u| {
                    (u.theme, u.animate, u.scale) = (theme(), animations(), scale(hwnd));
                    u.arrange();
                });
                dark_title(hwnd);
            }
            WM_MOUSEMOVE => {
                with(|u| {
                    let (x, y) = u.point(lp);
                    let act = u.layout.at(x, y).cloned();
                    u.hover(act);
                });
                let mut t =
                    TRACKMOUSEEVENT { cbSize: size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: hwnd, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut t);
            }
            WM_MOUSELEAVE => {
                with(|u| u.hover(None));
            }
            WM_SETCURSOR if lp.0 as u32 & 0xffff == HTCLIENT => {
                let cursor = match with(|u| u.page.hover.clone()).flatten() {
                    Some(Act::Code | Act::Address) => IDC_IBEAM,
                    Some(_) => IDC_HAND,
                    None => IDC_ARROW,
                };
                SetCursor(LoadCursorW(None, cursor).ok());
                return LRESULT(1);
            }
            WM_LBUTTONDOWN => {
                with(|u| {
                    let (x, y) = u.point(lp);
                    u.page.pressed = u.layout.at(x, y).cloned();
                    u.page.keyboard = false;
                    u.redraw();
                });
                SetCapture(hwnd);
            }
            WM_LBUTTONUP => {
                let _ = ReleaseCapture();
                let clicked = with(|u| {
                    let (x, y) = u.point(lp);
                    let now = u.layout.at(x, y).cloned();
                    u.page.pressed.take().filter(|p| now.as_ref() == Some(p))
                });
                if let Some(a) = clicked.flatten() {
                    act(hwnd, a);
                }
            }
            WM_MOUSEWHEEL => {
                with(|u| {
                    u.page.scroll -= (wp.0 >> 16) as i16 as f32 / 120.0 * 60.0;
                    u.arrange();
                });
            }
            WM_KEYDOWN => {
                let shift = GetKeyState(VK_SHIFT.0.into()) < 0;
                if let Some(a) = with(|u| u.key(VIRTUAL_KEY(wp.0 as u16), shift)).flatten() {
                    act(hwnd, a);
                }
            }
            // Ctrl+V: a code while pairing, and files otherwise.
            WM_CHAR if wp.0 == 0x16 => {
                let (files, text) = copied(hwnd);
                if with(|u| u.typable()) == Some(true) {
                    with(|u| u.typing(&text));
                } else if let Some(c) = core().filter(|_| !files.is_empty()) {
                    c.hold(files);
                    with(Ui::refresh);
                }
            }
            WM_CHAR => {
                if let Some(c) = char::from_u32(wp.0 as u32).filter(|c| !c.is_control() && *c != ' ') {
                    with(|u| u.typing(&c.to_string()));
                }
            }
            EVENT => events(hwnd),
            TRAY => match lp.0 as u32 {
                WM_LBUTTONUP => show(hwnd),
                WM_RBUTTONUP => tray_menu(hwnd),
                _ => {}
            },
            WM_COMMAND => command(hwnd, wp.0 & 0xffff),
            WM_HOTKEY => shortcut(hwnd),
            WM_CLOSE if in_tray() => hide(hwnd),
            WM_CLOSE => quit(hwnd),
            // Windows uses the last four bits itself.
            WM_SYSCOMMAND if wp.0 & 0xfff0 == SC_MINIMIZE as usize && in_tray() => hide(hwnd),
            // Windows is shutting down, and does not wait long.
            WM_ENDSESSION if wp.0 != 0 => {
                if let Some(c) = core() {
                    c.leave();
                }
            }
            WM_DESTROY => {
                tray(hwnd, NIM_DELETE);
                let _ = RevokeDragDrop(hwnd);
                PostQuitMessage(0);
            }
            // Explorer started again, and forgot every icon.
            m if m == taskbar_created() => {
                if in_tray() {
                    tray(hwnd, NIM_ADD);
                }
            }
            _ => return DefWindowProcW(hwnd, m, wp, lp),
        }
    }
    LRESULT(0)
}

fn taskbar_created() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: the name is a constant.
    *ID.get_or_init(|| unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) })
}

fn dark_title(hwnd: HWND) {
    let dark = BOOL::from(theme() == Theme::Dark);
    // SAFETY: Windows reads one BOOL.
    let _ = unsafe { DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&raw const dark).cast(), size_of::<BOOL>() as u32) };
}

pub fn run(config: pcsend::config::Config, quietly: bool) -> std::result::Result<(), Box<dyn std::error::Error>> {
    // SAFETY: the usual calls to open a window, all on this thread. Texts and structures outlive the calls that use them.
    unsafe {
        OleInitialize(None)?;
        let _ = SetCurrentProcessExplicitAppUserModelID(&HSTRING::from(APP_ID));
        let program: HINSTANCE = GetModuleHandleW(None)?.into();
        let icon = |size| LoadImageW(Some(program), PCWSTR(1 as _), IMAGE_ICON, GetSystemMetrics(size), GetSystemMetrics(size), LR_SHARED);
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(handle),
            hInstance: program,
            hIcon: HICON(icon(SM_CXICON)?.0),
            hIconSm: HICON(icon(SM_CXSMICON)?.0),
            lpszClassName: w!("pcsend"),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            return Err(windows_core::Error::from_thread().into());
        }
        let hwnd = CreateWindowExW(
            Default::default(),
            w!("pcsend"),
            w!("pcsend"),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            None,
            None,
            Some(program),
            None,
        )?;
        let k = scale(hwnd);
        let mut r = RECT { left: 0, top: 0, right: (SIZE.0 * k) as i32, bottom: (SIZE.1 * k) as i32 };
        AdjustWindowRectExForDpi(&mut r, WS_OVERLAPPEDWINDOW, false, Default::default(), GetDpiForWindow(hwnd))?;
        SetWindowPos(hwnd, None, 0, 0, r.right - r.left, r.bottom - r.top, SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE)?;
        dark_title(hwnd);

        let quiet = net::no_discovery();
        // Another program can have it.
        let keys = !quiet && RegisterHotKey(Some(hwnd), HOTKEY, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'S' as u32).is_ok();
        if !quiet {
            name_notifications(&config.home);
        }
        let window = hwnd.0 as isize;
        let core = Core::start(config, keys, move |e| tell(window, e))?;
        let view = core.view();
        let ui = Ui {
            hwnd,
            core: core.clone(),
            kit: Kit::new()?,
            target: None,
            page: Page::default(),
            view,
            layout: Layout::default(),
            scale: k,
            theme: theme(),
            animate: animations(),
            drawn: Instant::now(),
        };
        UI.with(|u| *u.borrow_mut() = Some(ui));
        if !quietly {
            core.pair();
        }
        with(Ui::refresh);
        let target: IDropTarget = Drop { hwnd: window, files: AtomicBool::new(false) }.into();
        RegisterDragDrop(hwnd, &target)?;
        if core.tray() {
            tray(hwnd, NIM_ADD);
        }
        match quietly {
            false => show(hwnd),
            true if core.tray() => {}
            true => drop(ShowWindow(hwnd, SW_SHOWMINNOACTIVE)),
        }

        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        // Direct2D does not like to be released as late as the end of the thread.
        UI.with(|u| u.borrow_mut().take());
        core.leave();
    }
    Ok(())
}
