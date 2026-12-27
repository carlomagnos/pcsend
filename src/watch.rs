//! Waits until something in a folder changes.

use crate::error::{Context, Result};
use crate::folder::Folder;
use crate::git::Git;
use crate::quick::{self, GitStamp, Listing};
use std::path::Path;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
};
use windows_sys::Win32::System::Threading::WaitForSingleObject;

/// Programs often save in several steps, so a change has to be this old.
const QUIET: Duration = Duration::from_millis(250);
/// Something that never stops writing must not hold everything else back.
const AT_MOST: Duration = Duration::from_secs(3);

/// Asks Windows to tell us about changes. This costs nothing while waiting.
pub struct Watcher(HANDLE);

impl Watcher {
    pub fn new(path: &Path) -> Result<Watcher> {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let kinds = FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME | FILE_NOTIFY_CHANGE_SIZE | FILE_NOTIFY_CHANGE_LAST_WRITE;
        // SAFETY: the path is null-terminated and outlives the call.
        let handle = unsafe { FindFirstChangeNotificationW(wide.as_ptr(), 1, kinds) };
        if handle == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error()).context(format!("cannot watch {}", path.display()));
        }
        Ok(Watcher(handle))
    }

    /// True if something changed within this time.
    fn wait(&self, time: Duration) -> bool {
        // SAFETY: the handle stays open as long as `self`.
        unsafe {
            let hit = WaitForSingleObject(self.0, time.as_millis().min(1 << 30) as u32) == WAIT_OBJECT_0;
            if hit {
                FindNextChangeNotification(self.0);
            }
            hit
        }
    }

    /// Waits for a change, then until the folder is quiet again.
    /// False if nothing happened within `time`.
    pub fn changed(&self, time: Duration) -> bool {
        if !self.wait(time) {
            return false;
        }
        let start = Instant::now();
        while start.elapsed() < AT_MOST && self.wait(QUIET) {}
        true
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        // SAFETY: the handle is open and not used after this.
        unsafe { FindCloseChangeNotification(self.0) };
    }
}

/// What a sync would look at. Ignored files are not part of it, so a build
/// that only writes those does not cause a sync.
#[derive(PartialEq)]
pub struct Seen(Listing, GitStamp);

pub fn seen(folder: &Folder, git: &Git) -> Result<Seen> {
    let now = quick::look(folder, git)?;
    Ok(Seen(now.listing, now.stamp))
}
