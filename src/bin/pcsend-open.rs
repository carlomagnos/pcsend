//! What Explorer starts for "Send with pcsend". It has no window of its own, so none flashes up.
#![windows_subsystem = "windows"]

use std::os::windows::process::CommandExt;
use std::process::Command;
use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW};

const NO_WINDOW: u32 = 0x0800_0000;

fn main() {
    // The person just clicked, so the app may come to the front.
    // SAFETY: takes no pointers.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    // Only the pcsend next to this program, never another one from the PATH.
    let run = std::env::current_exe().and_then(|me| {
        let mut c = Command::new(me.with_file_name("pcsend.exe"));
        c.arg("open").args(std::env::args_os().skip(1)).creation_flags(NO_WINDOW).output()
    });
    let problem = match run {
        Ok(o) if o.status.success() => return,
        Ok(o) => String::from_utf8_lossy(&o.stderr).trim().trim_start_matches("error: ").to_string(),
        Err(e) => format!("Cannot start pcsend.exe, which must be in the same folder as pcsend-open.exe: {e}"),
    };
    let wide = |s: &str| -> Vec<u16> { s.encode_utf16().chain([0]).collect() };
    let (text, title) = (wide(&problem), wide("pcsend"));
    // SAFETY: both strings end with a zero and outlive the call.
    unsafe { MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
}
