//! "Send with pcsend" when files or folders are right-clicked in Explorer.
//!
//! Explorer starts `pcsend-open.exe` once for each selected file, and each one hands its file to
//! the open app. All of it is in the current user's part of the registry, so it needs no admin rights.

use crate::error::{Context, Error, Kind, Result, err};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::*;

const TEXT: &str = "Send with pcsend";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// One entry for files and one for folders.
fn keys() -> [String; 2] {
    // Tests use a place that Explorer does not read.
    let classes = std::env::var("PCSEND_CLASSES").unwrap_or(r"Software\Classes".into());
    ["*", "Directory"].map(|kind| format!(r"{classes}\{kind}\shell\pcsend"))
}

fn command() -> Result<String> {
    let exe = std::env::current_exe().context("cannot find pcsend.exe")?.with_file_name("pcsend-open.exe");
    if !exe.is_file() {
        return err(Kind::Setup, format!("{} is missing. Keep it in the same folder as pcsend.exe", exe.display()));
    }
    Ok(format!("\"{}\" \"%1\"", exe.display()))
}

/// Writes a text to the current user's part of the registry.
pub fn set(key: &str, name: &str, value: &str) -> Result<()> {
    let (key, name, value) = (wide(key), wide(name), wide(value));
    // SAFETY: all strings end with a zero and outlive the call, and the size is in bytes.
    let code =
        unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), REG_SZ, value.as_ptr().cast(), value.len() as u32 * 2) };
    if code == ERROR_SUCCESS { Ok(()) } else { Err(failed(code)) }
}

fn failed(code: u32) -> Error {
    Error::new(Kind::Setup, format!("Windows did not save that: {}", std::io::Error::from_raw_os_error(code as i32)))
}

/// Removes one value. It is fine if there is none.
pub fn unset(key: &str, name: &str) -> Result<()> {
    let (key, name) = (wide(key), wide(name));
    // SAFETY: both strings end with a zero and outlive the call.
    match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        code => Err(failed(code)),
    }
}

/// The first byte of a value that is not a text.
pub fn first_byte(key: &str, name: &str) -> Option<u8> {
    let (key, name) = (wide(key), wide(name));
    let mut data = [0u8; 64];
    let mut size = data.len() as u32;
    // SAFETY: the buffer has the size that is given.
    let code = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_BINARY, null_mut(), data.as_mut_ptr().cast(), &mut size)
    };
    (code == ERROR_SUCCESS && size > 0).then_some(data[0])
}

pub fn get(key: &str, name: &str) -> Option<String> {
    let (key, name) = (wide(key), wide(name));
    let mut text = vec![0u16; 2048];
    let mut size = text.len() as u32 * 2;
    // SAFETY: the buffer has the size that is given, and Windows ends the text with a zero.
    let code = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr(), RRF_RT_REG_SZ, null_mut(), text.as_mut_ptr().cast(), &mut size)
    };
    (code == ERROR_SUCCESS).then(|| String::from_utf16_lossy(&text[..(size as usize / 2).saturating_sub(1)]))
}

/// True if both entries start the pcsend in this folder. After moving it, they have to be added again.
pub fn is_on() -> bool {
    command().is_ok_and(|c| keys().iter().all(|k| get(&format!(r"{k}\command"), "").as_ref() == Some(&c)))
}

pub fn add() -> Result<()> {
    let command = command()?;
    let icon = std::env::current_exe().context("cannot find pcsend.exe")?.display().to_string();
    for key in keys() {
        set(&key, "", TEXT)?;
        set(&key, "Icon", &icon)?;
        // Otherwise Explorer hides it when more than 15 files are selected.
        set(&key, "MultiSelectModel", "Player")?;
        set(&format!(r"{key}\command"), "", &command)?;
    }
    Ok(())
}

pub fn remove() -> Result<()> {
    for key in keys() {
        let key = wide(&key);
        // SAFETY: the string ends with a zero and outlives the call.
        match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, key.as_ptr()) } {
            ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => {}
            code => return Err(failed(code)),
        }
    }
    Ok(())
}
