//! Reads and hashes files.

use serde::{Deserialize, Serialize};
use std::fs::Metadata;
use std::path::Path;
use std::time::{Duration, UNIX_EPOCH};

/// Seconds and nanoseconds since 1970.
pub type Time = (i64, u32);
pub type Hash = [u8; 32];

/// Files up to this size are read into memory whole.
pub const SMALL: u64 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: String,
    pub size: u64,
    pub mtime: Time,
    pub hash: Hash,
}

fn stamp(m: &Metadata) -> std::io::Result<(u64, Time)> {
    let time = match m.modified()?.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i64, d.subsec_nanos()),
        // Before 1970: whole seconds are precise enough.
        Err(e) => (-(e.duration().as_secs() as i64) - 1, 0),
    };
    Ok((m.len(), time))
}

/// Gives a file its original time. Not being able to is harmless.
pub fn set_time(path: &Path, mtime: Time) {
    if let Ok(f) = std::fs::File::options().write(true).open(path) {
        set_file_time(&f, mtime);
    }
}

pub fn set_file_time(file: &std::fs::File, (secs, nanos): Time) -> bool {
    let time = match u64::try_from(secs) {
        Ok(s) => UNIX_EPOCH.checked_add(Duration::from_secs(s) + Duration::from_nanos(nanos.into())),
        Err(_) => UNIX_EPOCH.checked_sub(Duration::from_secs(secs.unsigned_abs())),
    };
    time.is_some_and(|t| file.set_modified(t).is_ok())
}

pub fn hash_file(path: &Path) -> std::io::Result<Hash> {
    hash_open(&std::fs::File::open(path)?, path)
}

/// Opening is the slow part of reading a small file, so it happens once.
fn hash_open(mut file: &std::fs::File, path: &Path) -> std::io::Result<Hash> {
    let mut h = blake3::Hasher::new();
    let size = file.metadata()?.len();
    if size > SMALL {
        // Uses every core.
        h.update_mmap_rayon(path)?;
    } else {
        let mut data = Vec::with_capacity(size as usize + 1);
        std::io::Read::read_to_end(&mut file, &mut data)?;
        h.update(&data);
    }
    Ok(*h.finalize().as_bytes())
}

/// A small file with its contents. `None` if it changed meanwhile.
pub fn read_small(path: &Path) -> std::io::Result<Option<(Contents, Vec<u8>)>> {
    let file = std::fs::File::open(path)?;
    let look = || file.metadata().and_then(|m| stamp(&m));
    let before = look()?;
    let mut data = Vec::with_capacity(before.0.min(SMALL) as usize + 1);
    // It may have grown a lot since it was listed.
    std::io::Read::read_to_end(&mut std::io::Read::take(&file, SMALL + 1), &mut data)?;
    let whole = data.len() as u64 == before.0 && before.0 <= SMALL && look()? == before;
    Ok(whole.then(|| ((before.0, before.1, *blake3::hash(&data).as_bytes()), data)))
}

type Contents = (u64, Time, Hash);

/// Size, time and hash. `None` if the file changed meanwhile.
pub fn read_file(path: &Path) -> std::io::Result<Option<Contents>> {
    let file = std::fs::File::open(path)?;
    let look = || file.metadata().and_then(|m| stamp(&m));
    let before = look()?;
    let hash = hash_open(&file, path)?;
    Ok((look()? == before).then_some((before.0, before.1, hash)))
}

pub fn hex(h: &Hash) -> String {
    blake3::Hash::from(*h).to_hex().to_string()
}
