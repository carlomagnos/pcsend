//! Writes Git's index and pack formats directly.
//!
//! Git would have to read every file again to build these. We already know the
//! contents, so nothing is read twice. Git still checks every pack we write.

use crate::error::{Context, Error, Kind, Result, err};
use crate::git::{Git, index_entries};
use crate::quick::Item;
use crate::scan::Hash;
use flate2::{Compression, write::ZlibEncoder};
use sha1::{Digest, Sha1};
use std::collections::{BTreeMap, HashSet};
use std::io::{BufWriter, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin};
use std::sync::Mutex;

fn unhex(text: &str) -> Option<[u8; 20]> {
    let mut out = [0u8; 20];
    if text.len() != 40 || !text.is_ascii() {
        return None;
    }
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The ID Git gives a file with this content.
pub fn blob_id(data: &[u8]) -> [u8; 20] {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", data.len()));
    h.update(data);
    h.finalize().into()
}

pub fn hex_id(id: &[u8; 20]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// Which of these objects exist, read from Git's own files. `None` if this
/// repo stores objects in a way that only Git should read.
pub fn exist(objects: &Path, ids: &[&str]) -> Option<HashSet<String>> {
    if objects.join("info/alternates").exists() || !objects.is_dir() || ids.iter().any(|i| i.len() != 40) {
        return None;
    }
    let mut found = HashSet::new();
    let mut left: Vec<(&str, [u8; 20])> = vec![];
    for id in ids {
        if objects.join(&id[..2]).join(&id[2..]).exists() {
            found.insert(id.to_string());
        } else {
            left.push((id, unhex(id)?));
        }
    }
    if left.is_empty() {
        return Some(found);
    }
    for e in std::fs::read_dir(objects.join("pack")).ok()?.flatten() {
        let path = e.path();
        if path.extension().is_none_or(|x| x != "idx") || !path.with_extension("pack").exists() {
            continue;
        }
        let index = PackIndex::open(&path)?;
        for (text, id) in &left {
            if index.has(id)? {
                found.insert(text.to_string());
            }
        }
    }
    Some(found)
}

/// True if `old` is found among the latest commits before `new`, which Git
/// keeps as single files at first. False means that Git has to decide.
pub fn is_recent_ancestor(objects: &Path, old: &str, new: &str) -> bool {
    let mut next = vec![new.to_string()];
    let mut seen = HashSet::new();
    while let Some(id) = next.pop() {
        if id == old {
            return true;
        }
        if id.len() != 40 || seen.len() > 200 || !seen.insert(id.clone()) {
            continue;
        }
        let Some(text) = read_loose(objects, &id).filter(|t| t.starts_with(b"commit ")) else { continue };
        let Some(start) = text.iter().position(|b| *b == 0) else { continue };
        let lines = text[start + 1..].split(|b| *b == b'\n').take_while(|l| !l.is_empty());
        next.extend(lines.filter_map(|l| String::from_utf8(l.strip_prefix(b"parent ")?.to_vec()).ok()));
    }
    false
}

/// Reads a small object that Git stores as a single file.
fn read_loose(objects: &Path, id: &str) -> Option<Vec<u8>> {
    let file = std::fs::File::open(objects.join(id.get(..2)?).join(id.get(2..)?)).ok()?;
    let mut text = vec![];
    flate2::read::ZlibDecoder::new(file).take(1 << 20).read_to_end(&mut text).ok()?;
    Some(text)
}

/// The folder listing a commit points to.
pub fn tree_of(objects: &Path, commit: &str) -> Option<String> {
    let text = read_loose(objects, commit)?;
    let start = text.iter().position(|b| *b == 0)? + 1;
    let line = text[start..].split(|b| *b == b'\n').next()?;
    let id = String::from_utf8(line.strip_prefix(b"tree ")?.to_vec()).ok()?;
    (text.starts_with(b"commit ") && id.len() == 40).then_some(id)
}

/// One file in Git's index.
pub struct Entry {
    pub path: String,
    pub mode: u32,
    pub id: [u8; 20],
    pub size: u32,
    /// Seconds, and nanoseconds if Git recorded them.
    pub mtime: (u32, u32),
}

/// Reads the index, and the ID of the full tree it matches if Git recorded one.
/// `None` for anything out of the ordinary, which Git should read instead.
pub fn read_index(path: &Path) -> Option<(Vec<Entry>, Option<String>)> {
    let data = std::fs::read(path).ok()?;
    let body = data.get(..data.len().checked_sub(20)?)?;
    let n = |at: usize| Some(u32::from_be_bytes(*body.get(at..at + 4)?.first_chunk()?));
    if body.get(..4)? != b"DIRC" || n(4)? != 2 {
        return None;
    }
    let mut entries = Vec::with_capacity((n(8)? as usize).min(1 << 20));
    let mut at = 12;
    for _ in 0..n(8)? {
        let flags = u16::from_be_bytes(*body.get(at + 60..at + 62)?.first_chunk()?);
        // Conflicts, and files that Git was told not to watch.
        if flags & 0xF000 != 0 {
            return None;
        }
        let rest = body.get(at + 62..)?;
        let len = rest.iter().position(|b| *b == 0)?;
        entries.push(Entry {
            path: String::from_utf8(rest[..len].to_vec()).ok()?,
            mode: n(at + 24)?,
            id: *body.get(at + 40..at + 60)?.first_chunk()?,
            size: n(at + 36)?,
            mtime: (n(at + 8)?, n(at + 12)?),
        });
        at += (62 + len) / 8 * 8 + 8;
    }
    let mut tree = None;
    while at < body.len() {
        let (name, len) = (body.get(at..at + 4)?, n(at + 4)? as usize);
        let part = body.get(at + 8..(at + 8).checked_add(len)?)?;
        // Git may only ignore extensions that start with a capital letter.
        if !name[0].is_ascii_uppercase() {
            return None;
        }
        if name == b"TREE" {
            // An empty name, then the number of files, or -1 if out of date.
            let line = part.strip_prefix(b"\0")?;
            let end = line.iter().position(|b| *b == b'\n')?;
            if !line.starts_with(b"-") {
                tree = Some(hex_id(line.get(end + 1..end + 21)?.first_chunk()?));
            }
        }
        at += 8 + len;
    }
    Some((entries, tree))
}

/// Reads branches, tags and other refs. Symbolic ones are left out.
pub fn read_refs(git: &Path) -> Option<BTreeMap<String, String>> {
    fn add(dir: &Path, name: &str, out: &mut BTreeMap<String, String>) -> Option<()> {
        for e in std::fs::read_dir(dir).ok()? {
            let e = e.ok()?;
            let name = format!("{name}/{}", e.file_name().into_string().ok()?);
            if e.file_type().ok()?.is_dir() {
                add(&e.path(), &name, out)?;
                continue;
            }
            let text = std::fs::read_to_string(e.path()).ok()?;
            if text.starts_with("ref: ") {
                out.remove(&name);
                continue;
            }
            unhex(text.trim_end())?;
            out.insert(name, text.trim_end().into());
        }
        Some(())
    }
    if git.join("reftable").exists() {
        return None;
    }
    let mut out = BTreeMap::new();
    match std::fs::read_to_string(git.join("packed-refs")) {
        Ok(text) => {
            for line in text.lines().filter(|l| !l.starts_with(['#', '^'])) {
                let (id, name) = line.split_once(' ')?;
                unhex(id)?;
                out.insert(name.into(), id.into());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    add(&git.join("refs"), "refs", &mut out)?;
    Some(out)
}

/// A version 2 pack index: a table of counts, then sorted IDs.
struct PackIndex(std::fs::File);

impl PackIndex {
    fn read<const N: usize>(&self, at: u64) -> Option<[u8; N]> {
        use std::os::windows::fs::FileExt;
        let mut buf = [0u8; N];
        (self.0.seek_read(&mut buf, at).ok()? == N).then_some(buf)
    }

    fn open(path: &Path) -> Option<PackIndex> {
        let i = PackIndex(std::fs::File::open(path).ok()?);
        (i.read::<8>(0)? == *b"\xfftOc\0\0\0\x02").then_some(i)
    }

    fn has(&self, id: &[u8; 20]) -> Option<bool> {
        let count = |n: u64| Some(u64::from(u32::from_be_bytes(self.read::<4>(8 + n * 4)?)));
        let first = u64::from(id[0]);
        let (mut low, mut high) = (if first == 0 { 0 } else { count(first - 1)? }, count(first)?);
        while low < high {
            let mid = low + (high - low) / 2;
            match self.read::<20>(8 + 1024 + mid * 20)?.cmp(id) {
                std::cmp::Ordering::Equal => return Some(true),
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
            }
        }
        Some(false)
    }
}

/// Writes a version 2 index. `known` gives the file details for paths whose
/// content matches the entry. For the others Git compares contents when needed.
pub fn write_index(listing: &str, known: impl Fn(&str) -> Option<Item>, to: &Path) -> Result<()> {
    let bad = || Error::new(Kind::Rejected, "the other PC sent invalid Git data");
    let mut entries: Vec<(&str, u32, [u8; 20], u16)> = vec![];
    for (path, meta) in index_entries(listing) {
        let mut p = meta.split(' ');
        let mode = p.next().and_then(|m| u32::from_str_radix(m, 8).ok()).ok_or_else(bad)?;
        let id = p.next().and_then(unhex).ok_or_else(bad)?;
        let stage = p.next().and_then(|s| s.parse::<u16>().ok()).filter(|s| *s < 4).ok_or_else(bad)?;
        if !matches!(mode, 0o100644 | 0o100755 | 0o120000 | 0o160000) {
            return Err(bad());
        }
        entries.push((path, mode, id, stage));
    }
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()).then(a.3.cmp(&b.3)));
    let mut out = Vec::with_capacity(entries.len() * 100 + 32);
    out.extend_from_slice(b"DIRC");
    out.extend_from_slice(&2u32.to_be_bytes());
    out.extend_from_slice(&(entries.len() as u32).to_be_bytes());
    for (path, mode, id, stage) in entries {
        let start = out.len();
        let item = known(path);
        let mut n = |v: u32| out.extend_from_slice(&v.to_be_bytes());
        let (c, m, size) = item.map_or(((0, 0), (0, 0), 0), |i| (i.ctime, i.mtime, i.size));
        // Git keeps the low 32 bits of each value.
        [c.0 as u32, c.1, m.0 as u32, m.1, 0, 0, mode, 0, 0, size as u32].into_iter().for_each(&mut n);
        out.extend_from_slice(&id);
        out.extend_from_slice(&(stage << 12 | path.len().min(0xFFF) as u16).to_be_bytes());
        out.extend_from_slice(path.as_bytes());
        // One to eight zeros, so each entry has a multiple of eight bytes.
        let len = out.len() - start;
        out.resize(start + (len / 8 + 1) * 8, 0);
    }
    let sum: [u8; 20] = Sha1::digest(&out).into();
    out.extend_from_slice(&sum);
    std::fs::write(to, out).context("cannot write staged files")
}

/// Turns file contents into Git objects while they arrive.
pub struct BlobPack {
    wanted: HashSet<Hash>,
    git: Mutex<Option<Sink>>,
}

struct Sink {
    child: Child,
    out: Option<BufWriter<ChildStdin>>,
    sum: Sha1,
    left: usize,
}

impl Sink {
    fn write(&mut self, data: &[u8]) {
        self.sum.update(data);
        // If Git stopped, `finish` reports why.
        if let Some(out) = &mut self.out {
            let _ = out.write_all(data);
        }
    }

    /// Lets Git check the pack while other data still arrives.
    fn close(&mut self) {
        let sum: [u8; 20] = self.sum.clone().finalize().into();
        if let Some(mut out) = self.out.take() {
            let _ = out.write_all(&sum).and_then(|_| out.flush());
        }
    }
}

impl BlobPack {
    pub fn start(git: &Git, wanted: Vec<Hash>) -> Result<BlobPack> {
        let wanted: HashSet<Hash> = wanted.into_iter().collect();
        if wanted.is_empty() {
            return Ok(BlobPack { wanted, git: Mutex::new(None) });
        }
        let mut child = git.unpack()?;
        let out = BufWriter::with_capacity(1 << 20, child.stdin.take().expect("piped"));
        let mut sink = Sink { child, out: Some(out), sum: Sha1::new(), left: wanted.len() };
        sink.write(b"PACK");
        sink.write(&2u32.to_be_bytes());
        sink.write(&(wanted.len() as u32).to_be_bytes());
        Ok(BlobPack { wanted, git: Mutex::new(Some(sink)) })
    }

    pub fn add(&self, hash: &Hash, data: &[u8]) -> Result<()> {
        if !self.wanted.contains(hash) {
            return Ok(());
        }
        // Type 3 (blob) and the size, in Git's variable-length form.
        let mut size = data.len();
        let mut entry = vec![3 << 4 | (size & 15) as u8];
        size >>= 4;
        while size > 0 {
            *entry.last_mut().expect("not empty") |= 0x80;
            entry.push((size & 0x7F) as u8);
            size >>= 7;
        }
        let mut z = ZlibEncoder::new(entry, Compression::fast());
        let entry = z.write_all(data).and_then(|_| z.finish()).context("cannot compress a file")?;
        if let Some(sink) = self.git.lock().unwrap().as_mut() {
            sink.write(&entry);
            sink.left = sink.left.checked_sub(1).ok_or_else(|| Error::new(Kind::Rejected, "a file was sent twice"))?;
            if sink.left == 0 {
                sink.close();
            }
        }
        Ok(())
    }

    pub fn finish(self) -> Result<()> {
        let Some(mut sink) = self.git.into_inner().unwrap() else { return Ok(()) };
        if sink.left > 0 {
            let _ = sink.child.kill();
            let _ = sink.child.wait();
            return err(Kind::Interrupted, "some content did not arrive");
        }
        finish_unpack(sink.child)
    }
}

pub fn finish_unpack(child: Child) -> Result<()> {
    let out = child.wait_with_output().context("cannot run Git")?;
    if out.status.success() {
        return Ok(());
    }
    err(Kind::Checksum, format!("Git rejected the history: {}", String::from_utf8_lossy(&out.stderr).trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blob_ids_match_git() {
        assert_eq!(hex_id(&blob_id(b"")), "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391");
        assert_eq!(hex_id(&blob_id(b"hello\n")), "ce013625030ba8dba906f756967f9e9ca394464a");
    }
}
