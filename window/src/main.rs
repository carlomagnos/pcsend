//! The pcsend window. What it does is in the pcsend library, which the commands also use.
#![windows_subsystem = "windows"]

mod core;
mod draw;
mod page;
mod win;

use pcsend::config::Config;
use pcsend::door::{self, Call};
use windows::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow, MB_ICONERROR, MB_OK, MessageBoxW};
use windows_core::{HSTRING, w};

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::open()?;
    if let Some(open) = door::knock(&config)? {
        // The person just started this one, so the open one may come to the front.
        // SAFETY: takes no pointers.
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        door::ask(open, &Call::Open(vec![]), |_| {})?;
        return Ok(());
    }
    win::run(config)
}

fn main() {
    // Windows starts this program again with admin rights to change the firewall.
    if std::env::args().nth(1).as_deref() == Some("firewall") {
        std::process::exit(pcsend::cli::main());
    }
    if let Err(e) = run() {
        let text = HSTRING::from(format!("pcsend could not open: {e}"));
        // SAFETY: the text outlives the call.
        unsafe { MessageBoxW(None, &text, w!("pcsend"), MB_OK | MB_ICONERROR) };
        std::process::exit(1);
    }
}
