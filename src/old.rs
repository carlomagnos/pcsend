//! Removes what versions before 0.7 left behind: saved keys, paired PCs and Send to shortcuts.
//!
//! Their login task needs admin approval, so the app asks about that one.

use crate::config::Config;
use std::fs::File;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const FILES: [&str; 8] =
    ["peers.json", "peers.lock", "cert.der", "key.dpapi", "receive.json", "receive.stop", "receive.error", "receive.lock"];

/// True while an old background receiver runs. Asks it to stop, and it does once nothing is arriving.
fn still_receiving(config: &Config) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let lock = File::options().write(true).open(config.home.join("receive.lock"));
        if !lock.is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock))) {
            return false;
        }
        if Instant::now() > end {
            return true;
        }
        let _ = File::create(config.home.join("receive.stop"));
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn send_to() -> Option<PathBuf> {
    if let Some(folder) = std::env::var_os("PCSEND_SENDTO") {
        return Some(folder.into());
    }
    // Tests and extra setups leave the real one alone.
    let own = std::env::var_os("PCSEND_HOME").is_some();
    (!own).then(|| Some(PathBuf::from(std::env::var_os("APPDATA")?).join(r"Microsoft\Windows\SendTo")))?
}

/// Tries again at the next start if something is in use.
pub fn clean(config: &Config) {
    for e in send_to().and_then(|f| std::fs::read_dir(f).ok()).into_iter().flatten().flatten() {
        // Only pcsend gave shortcuts names like this.
        if e.file_name().to_string_lossy().ends_with(" (pcsend).lnk") {
            let _ = std::fs::remove_file(e.path());
        }
    }
    if !still_receiving(config) {
        FILES.iter().for_each(|f| drop(std::fs::remove_file(config.home.join(f))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_old_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let keep = ["settings.json", "arrived", "receive.log"];
        FILES.iter().chain(&keep).for_each(|f| std::fs::write(dir.path().join(f), "x").unwrap());
        clean(&Config::at(dir.path().into()));
        let mut left: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        left.sort();
        assert_eq!(left, ["arrived", "receive.log", "settings.json"]);
    }
}
