//! The Windows clipboard: plain text, and next to it the same text with its formatting as HTML.

use crate::error::{Error, Kind, Result, err};
use crate::text::Text;
use std::time::Duration;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock};

const PLAIN: u32 = 13;
const START: &str = "<!--StartFragment-->";
const END: &str = "<!--EndFragment-->";

fn html_format() -> u32 {
    let name: Vec<u16> = "HTML Format\0".encode_utf16().collect();
    // SAFETY: the name ends with a zero.
    unsafe { RegisterClipboardFormatW(name.as_ptr()) }
}

/// Closes the clipboard again, because other programs cannot use it until then.
struct Open;

impl Open {
    fn new() -> Result<Open> {
        own_for_tests();
        // Another program can be using it for a moment.
        for _ in 0..25 {
            // SAFETY: takes no pointers.
            if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
                return Ok(Open);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        err(Kind::Busy, "another program is using the clipboard. Try again")
    }

    fn get(&self, format: u32) -> Option<Vec<u8>> {
        // SAFETY: the clipboard is open, so the memory stays valid until it is copied. Its size comes from Windows.
        unsafe {
            let handle = GetClipboardData(format);
            let at = if handle.is_null() { std::ptr::null_mut() } else { GlobalLock(handle) };
            if at.is_null() {
                return None;
            }
            let data = std::slice::from_raw_parts(at.cast::<u8>(), GlobalSize(handle)).to_vec();
            GlobalUnlock(handle);
            Some(data)
        }
    }

    fn set(&self, format: u32, data: &[u8]) -> Result<()> {
        let failed = || Error::new(Kind::Internal, format!("cannot copy: {}", std::io::Error::last_os_error()));
        // SAFETY: the memory has room for the data. Windows owns it once it is set, and it is freed if that fails.
        unsafe {
            let handle = GlobalAlloc(GMEM_MOVEABLE, data.len());
            let at = if handle.is_null() { std::ptr::null_mut() } else { GlobalLock(handle) };
            if at.is_null() {
                return Err(failed());
            }
            std::ptr::copy_nonoverlapping(data.as_ptr(), at.cast(), data.len());
            GlobalUnlock(handle);
            if SetClipboardData(format, handle).is_null() {
                let e = failed();
                GlobalFree(handle);
                return Err(e);
            }
        }
        Ok(())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this thread opened it.
        unsafe { CloseClipboard() };
    }
}

/// The text that was copied last.
pub fn read() -> Result<Text> {
    let open = Open::new()?;
    let plain = open.get(PLAIN).map(|b| {
        let units: Vec<u16> = b.as_chunks().0.iter().map(|c| u16::from_le_bytes(*c)).take_while(|&u| u != 0).collect();
        String::from_utf16_lossy(&units)
    });
    let html = open.get(html_format()).and_then(|b| unwrap(&b));
    drop(open);
    let text = Text::new(plain.unwrap_or_default(), html);
    if text.plain.is_empty() { err(Kind::Usage, "there is no text to send. Copy some first") } else { Ok(text) }
}

/// Replaces what was copied.
pub fn write(text: &Text) -> Result<()> {
    let open = Open::new()?;
    // SAFETY: the clipboard is open.
    unsafe { EmptyClipboard() };
    // Older Windows programs show other line ends as one long line.
    let plain: Vec<u8> = text.plain.replace('\n', "\r\n").encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    open.set(PLAIN, &plain)?;
    if let Some(html) = &text.html {
        open.set(html_format(), &wrap(html))?;
    }
    Ok(())
}

/// Takes the HTML out of what Windows puts around it. The page it came from is left behind.
fn unwrap(data: &[u8]) -> Option<String> {
    let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
    let data = &data[..end];
    let number = |name: &str| {
        let head = String::from_utf8_lossy(&data[..data.len().min(1000)]).into_owned();
        head.lines().find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.trim().parse::<usize>().ok())
    };
    let part = |from, to| Some(String::from_utf8_lossy(data.get(number(from)?..number(to)?)?).into_owned());
    // Around the selected part, Word and Excel describe their styles.
    let whole = part("StartHTML", "EndHTML").filter(|h| h.contains(START) && h.contains(END));
    whole.or_else(|| part("StartFragment", "EndFragment")).filter(|h| !h.trim().is_empty())
}

fn wrap(html: &str) -> Vec<u8> {
    let marked = html.find(START).is_some_and(|s| html[s..].contains(END));
    let html = if marked { html.to_string() } else { format!("<html><body>{START}{html}{END}</body></html>") };
    let head = |a: usize, b: usize, c: usize, d: usize| {
        format!("Version:0.9\r\nStartHTML:{a:010}\r\nEndHTML:{b:010}\r\nStartFragment:{c:010}\r\nEndFragment:{d:010}\r\n")
    };
    let at = head(0, 0, 0, 0).len();
    let (from, to) = (html.find(START).unwrap_or(0) + START.len(), html.rfind(END).unwrap_or(html.len()));
    let mut all = head(at, at + html.len(), at + from, at + to).into_bytes();
    all.extend(html.as_bytes());
    all.push(0);
    all
}

/// Each window station has its own clipboard, so tests never touch what a person copied.
fn own_for_tests() {
    use windows_sys::Win32::System::StationsAndDesktops::{CreateWindowStationW, SetProcessWindowStation};
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !cfg!(test) && std::env::var_os("PCSEND_OWN_CLIPBOARD").is_none() {
        return;
    }
    const ALL: u32 = 0x000F_037F;
    // SAFETY: without a name Windows chooses one. The handle stays open until the program ends.
    ONCE.call_once(|| unsafe {
        let station = CreateWindowStationW(std::ptr::null(), 0, ALL, std::ptr::null());
        assert!(!station.is_null() && SetProcessWindowStation(station) != 0, "no clipboard for tests");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting_survives_the_clipboard() {
        let html = "<ul><li><b>Leche</b> ñ 😀</li></ul>";
        let text = Text::new("• Leche ñ 😀\n\n  • dos  espacios\n".into(), Some(html.into()));
        write(&text).unwrap();
        let back = read().unwrap();
        assert_eq!(back.plain, text.plain);
        assert!(back.html.as_ref().unwrap().contains(html));
        // Copying what came from the clipboard does not wrap it again.
        write(&back).unwrap();
        assert_eq!(read().unwrap(), back);
        // Old formatting does not stay next to new text.
        write(&Text::new("plain".into(), None)).unwrap();
        assert_eq!(read().unwrap(), Text::new("plain".into(), None));
    }

    #[test]
    fn strange_html_is_not_trusted() {
        for bad in ["", "StartHTML:5\r\nEndHTML:2\r\n", "StartFragment:1\r\nEndFragment:99999\r\n", "StartFragment:-1\r\nEndFragment:x"] {
            assert_eq!(unwrap(bad.as_bytes()), None, "{bad}");
        }
        let w = wrap("<b>ñ</b>");
        assert!(unwrap(&w).unwrap().contains("<b>ñ</b>"));
        let from = String::from_utf8_lossy(&w).lines().find_map(|l| l.strip_prefix("StartFragment:")?.parse::<usize>().ok()).unwrap();
        assert!(w[from..].starts_with("<b>ñ</b><!--End".as_bytes()));
    }
}
