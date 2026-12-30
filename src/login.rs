//! Starts the window when the person signs in to Windows. Off unless they turn it on in its settings.
//!
//! It is an entry in the current user's part of the registry, so it needs no admin rights, and
//! Windows also lists it under its own startup apps.

use crate::error::{Context, Kind, Result, err};
use crate::menu;

const NAME: &str = "pcsend";
/// What Windows starts the window with, so it stays out of the way.
pub const QUIETLY: &str = "startup";

/// Where Windows keeps what it starts, and what was turned off in its own settings.
fn keys() -> (String, String) {
    // Tests use a place that Windows does not read.
    let base = std::env::var("PCSEND_RUN").unwrap_or(r"Software\Microsoft\Windows\CurrentVersion".into());
    (format!(r"{base}\Run"), format!(r"{base}\Explorer\StartupApproved\Run"))
}

fn command() -> Result<String> {
    let exe = std::env::current_exe().context("cannot find pcsend-app.exe")?.with_file_name("pcsend-app.exe");
    if !exe.is_file() {
        return err(Kind::Setup, format!("{} is missing", exe.display()));
    }
    Ok(format!("\"{}\" {QUIETLY}", exe.display()))
}

/// True if Windows starts the pcsend in this folder.
pub fn is_on() -> bool {
    let (run, approved) = keys();
    // An odd first byte means it was turned off in the settings of Windows or in Task Manager.
    let off = menu::first_byte(&approved, NAME).is_some_and(|b| b & 1 == 1);
    !off && command().is_ok_and(|c| menu::get(&run, NAME) == Some(c))
}

pub fn add() -> Result<()> {
    let (run, approved) = keys();
    menu::unset(&approved, NAME)?;
    menu::set(&run, NAME, &command()?)
}

pub fn remove() -> Result<()> {
    menu::unset(&keys().0, NAME)
}
