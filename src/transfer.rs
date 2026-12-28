//! Moves the contents of files between the two PCs.

use crate::delta::{self, Piece, Sketch};
use crate::error::{Context, Error, Kind, Result, err};
use crate::files::{self, FileEntry, Hash, SMALL};
use crate::net::{self, Conn, Frame, decode, unpack};
use crate::proto::{Reply, Transfer};
use crate::staging::Staging;
use rayon::prelude::*;
use std::collections::HashMap;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, mpsc};

const CHUNK: usize = 1 << 20;

// ---- sending ----

pub fn stopped(conn: &Conn) -> Result<()> {
    if conn.has_incoming() { err(Kind::Interrupted, "the other PC stopped the transfer") } else { Ok(()) }
}

/// Tells the other PC that sending failed. If it stopped first, its reason is the useful one.
pub fn their_reason(conn: &mut Conn, ours: Error, there: impl Fn(Error) -> Error) -> Error {
    if conn.has_incoming()
        && let Ok(Reply::Failed(theirs)) = conn.recv()
    {
        return there(theirs);
    }
    let _ = conn.send(&Transfer::Cancel(ours.clone()));
    ours
}

/// Sends the contents that are needed. Paths in `by_hash` are full paths on this PC.
/// `progress` gets the bytes done and in total, and can stop it with an error.
pub fn send_files(
    conn: &mut Conn,
    by_hash: &HashMap<Hash, &FileEntry>,
    need: &[Hash],
    partial: &[(Hash, u64)],
    sketches: &[(Hash, Sketch)],
    progress: &mut dyn FnMut(u64, u64) -> Result<()>,
) -> Result<()> {
    let files: Vec<&FileEntry> = need
        .iter()
        .map(|h| by_hash.get(h).copied().ok_or_else(|| Error::new(Kind::Rejected, "unknown content was requested")))
        .collect::<Result<_>>()?;
    let total = files.iter().map(|f| f.size).sum();
    let mut done = 0;
    let (small, large): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| f.size <= SMALL);
    let changed = |f: &FileEntry| Error::new(Kind::Interrupted, format!("{} changed while it was being sent", f.path));
    let mut groups: Vec<Vec<&FileEntry>> = vec![];
    let mut room = 0;
    for f in small {
        if room < f.size.max(1024) {
            groups.push(vec![]);
            room = SMALL;
        }
        room = room.saturating_sub(f.size.max(1024));
        groups.last_mut().expect("just added").push(f);
    }
    ahead(
        |out| {
            for some in groups.chunks(8) {
                let read: Vec<Result<_>> = some
                    .par_iter()
                    .map(|group| {
                        let mut all = vec![];
                        for f in group {
                            let data = std::fs::read(Path::new(&f.path)).map_err(|_| changed(f))?;
                            if blake3::hash(&data).as_bytes() != &f.hash {
                                return Err(changed(f));
                            }
                            all.extend_from_slice(&data);
                        }
                        let packed = net::pack(&all);
                        let list = group.iter().map(|f| (f.hash, f.size as u32)).collect();
                        let size = all.len() as u64;
                        Ok((Transfer::Batch(list, packed.is_some()), packed.unwrap_or(all), size))
                    })
                    .collect();
                if !read.into_iter().all(|r| out.send(r).is_ok()) {
                    return;
                }
            }
        },
        |(message, data, size)| {
            conn.queue(&message)?;
            conn.data(&data)?;
            done += size;
            progress(done, total)?;
            stopped(conn)
        },
    )?;
    for f in large {
        // Continues where an interrupted transfer stopped.
        let have = partial.iter().find(|(h, n)| *h == f.hash && *n < f.size).map_or(0, |(_, n)| *n);
        let (pieces, send) = match sketches.iter().find(|(h, _)| *h == f.hash) {
            Some((_, old)) => delta::pieces(Path::new(&f.path), have, f.size, old).map_err(|_| changed(f))?,
            None => (vec![Piece::New(f.size - have)], vec![(have, f.size - have)]),
        };
        conn.queue(&Transfer::File(f.hash, pieces))?;
        // A frame never crosses from one range into the next.
        let blocks =
            send.into_iter().flat_map(|(at, len)| (0..len).step_by(CHUNK).map(move |i| (at + i, (len - i).min(CHUNK as u64) as usize)));
        let blocks: Vec<(u64, usize)> = blocks.collect();
        // What the other PC has counts as done.
        done += f.size - blocks.iter().map(|(_, len)| *len as u64).sum::<u64>();
        ahead(
            |out| {
                let read = || -> Result<()> {
                    let file = std::fs::File::open(Path::new(&f.path)).map_err(|_| changed(f))?;
                    let mut compress = true;
                    for some in blocks.chunks(8) {
                        let mut chunks = vec![];
                        for (at, len) in some {
                            let mut buf = vec![0u8; *len];
                            delta::read_at(&file, *at, &mut buf).map_err(|_| changed(f))?;
                            chunks.push(buf);
                        }
                        // Videos and archives do not get smaller, so stop trying.
                        compress = compress && net::pack(&chunks[0]).is_some();
                        let ready: Vec<_> = chunks
                            .into_par_iter()
                            .map(|c| match compress.then(|| net::pack(&c)).flatten() {
                                Some(p) => (c.len() as u64, true, p),
                                None => (c.len() as u64, false, c),
                            })
                            .collect();
                        if !ready.into_iter().all(|c| out.send(Ok(c)).is_ok()) {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(e) = read() {
                    let _ = out.send(Err(e));
                }
            },
            |(size, packed, data)| {
                done += size;
                progress(done, total)?;
                if packed { conn.packed(&data) } else { conn.data(&data) }?;
                stopped(conn)
            },
        )?;
    }
    Ok(())
}

/// Prepares data on another thread while earlier data is being sent.
pub fn ahead<T: Send>(make: impl FnOnce(mpsc::SyncSender<Result<T>>) + Send, mut send: impl FnMut(T) -> Result<()>) -> Result<()> {
    std::thread::scope(|s| {
        let (tx, rx) = mpsc::sync_channel(8);
        s.spawn(move || make(tx));
        for item in rx {
            send(item?)?;
        }
        Ok(())
    })
}

// ---- receiving ----

type Batch = (Vec<(Hash, u32)>, bool, Vec<u8>);

/// Stores what arrives, on several threads.
pub struct Receiver<'a> {
    pub staging: &'a Staging,
    pub need: &'a HashMap<Hash, &'a FileEntry>,
    pub partial: &'a HashMap<Hash, u64>,
    /// Older versions of large files, and where their pieces are.
    pub old: &'a OldVersions,
}

type OldVersions = HashMap<Hash, (PathBuf, Vec<delta::Cut>)>;

impl Receiver<'_> {
    pub fn run(&self, conn: &mut Conn) -> Result<()> {
        let failure: Mutex<Option<Error>> = Mutex::default();
        let (tx, rx) = mpsc::sync_channel::<Batch>(16);
        let rx = Mutex::new(rx);
        let workers = std::thread::available_parallelism().map_or(8, |n| n.get() * 2).min(16);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| {
                    loop {
                        let Ok(batch) = ({ rx.lock().unwrap().recv() }) else { break };
                        if failure.lock().unwrap().is_none()
                            && let Err(e) = self.store(batch)
                        {
                            failure.lock().unwrap().get_or_insert(e);
                        }
                    }
                });
            }
            let result = self.read(conn, &tx, &failure);
            drop(tx);
            result
        })?;
        failure.into_inner().unwrap().map_or(Ok(()), Err)
    }

    fn store(&self, (list, packed, data): Batch) -> Result<()> {
        let data = if packed { unpack(&data)? } else { data };
        let mut rest = &data[..];
        let mut stored = vec![];
        for (hash, size) in list {
            let f = self.wanted(&hash, size.into())?;
            let Some((data, after)) = rest.split_at_checked(size as usize) else { return err(Kind::Rejected, "unexpected data") };
            rest = after;
            if blake3::hash(data).as_bytes() != &hash {
                return err(Kind::Checksum, "a file arrived damaged");
            }
            // A half-written file is found by `Staging::check` before the next use.
            let write = || -> std::io::Result<()> {
                let mut file = std::fs::File::create(self.staging.path(&hash))?;
                file.write_all(data)?;
                files::set_file_time(&file, f.mtime);
                Ok(())
            };
            write().context("cannot store a file there")?;
            stored.push(hash);
        }
        self.staging.add(stored);
        Ok(())
    }

    fn wanted(&self, hash: &Hash, size: u64) -> Result<&FileEntry> {
        let f = self.need.get(hash).filter(|f| f.size == size);
        f.copied().ok_or_else(|| Error::new(Kind::Rejected, "a file was sent that was not requested"))
    }

    fn read(&self, conn: &mut Conn, small: &mpsc::SyncSender<Batch>, failure: &Mutex<Option<Error>>) -> Result<()> {
        loop {
            if let Some(e) = failure.lock().unwrap().take() {
                return Err(e);
            }
            match conn.recv()? {
                Transfer::Commit => return Ok(()),
                Transfer::Cancel(e) => return Err(e),
                Transfer::Batch(list, packed) => match conn.frame_in()? {
                    Frame::Data(d) => {
                        let _ = small.send((list, packed, d));
                    }
                    Frame::Message(_) => return err(Kind::Rejected, "unexpected message"),
                },
                Transfer::File(hash, pieces) => self.read_large(conn, hash, &pieces)?,
            }
        }
    }

    /// Passes on what a file consists of, in order: new data, and pieces of the old version.
    fn read_pieces(
        &self,
        conn: &mut Conn,
        pieces: &[Piece],
        old: Option<(&[delta::Cut], &std::fs::File)>,
        mut left: u64,
        out: mpsc::SyncSender<Vec<u8>>,
    ) -> Result<()> {
        let wrong = || Error::new(Kind::Rejected, "unexpected data");
        let mut add = |d: Vec<u8>| -> Result<()> {
            left = left.checked_sub(d.len() as u64).ok_or_else(wrong)?;
            out.send(d).map_err(|_| Error::new(Kind::Internal, "cannot store a file there"))
        };
        for piece in pieces {
            match piece {
                Piece::Old(first, count) => {
                    let (cuts, from) = old.ok_or_else(wrong)?;
                    let range = *first as usize..(*first as usize).saturating_add(*count as usize);
                    let cuts = cuts.get(range).filter(|c| !c.is_empty()).ok_or_else(wrong)?;
                    let (mut at, end) = (cuts[0].start, cuts[cuts.len() - 1].start + cuts[cuts.len() - 1].len);
                    while at < end {
                        let mut buf = vec![0; (end - at).min(4 << 20) as usize];
                        delta::read_at(from, at, &mut buf).context("cannot read a file there")?;
                        at += buf.len() as u64;
                        add(buf)?;
                    }
                }
                Piece::New(len) => {
                    let mut new = *len;
                    while new > 0 {
                        match conn.frame_in()? {
                            Frame::Data(d) if !d.is_empty() && d.len() as u64 <= new => {
                                new -= d.len() as u64;
                                add(d)?;
                            }
                            Frame::Message(m) => match decode(&m)? {
                                Transfer::Cancel(e) => return Err(e),
                                _ => return err(Kind::Rejected, "unexpected message"),
                            },
                            _ => return Err(wrong()),
                        }
                    }
                }
            }
        }
        if left > 0 { Err(wrong()) } else { Ok(()) }
    }

    fn read_large(&self, conn: &mut Conn, hash: Hash, pieces: &[Piece]) -> Result<()> {
        let store = "cannot store a file there";
        let have = self.partial.get(&hash).copied().unwrap_or(0);
        let f = self.need.get(&hash).ok_or_else(|| Error::new(Kind::Rejected, "a file was sent that was not requested"))?;
        let temp = self.staging.partial(&hash);
        let mut hasher = blake3::Hasher::new();
        if have > 0 {
            hasher.update_mmap_rayon(&temp).context("cannot read a file there")?;
        }
        let file = std::fs::File::options().write(true).create(true).truncate(have == 0).open(&temp);
        let mut file = file.context(store)?;
        file.seek(SeekFrom::Start(have)).context(store)?;
        let old = self.old.get(&hash);
        let old_file = old.map(|(p, _)| std::fs::File::open(p)).transpose().context("cannot read a file there")?;
        // Stores one block while the next one arrives.
        std::thread::scope(|scope| {
            let (tx, blocks) = mpsc::sync_channel::<Vec<u8>>(8);
            let (file, hasher) = (&mut file, &mut hasher);
            let writer = scope.spawn(move || {
                blocks.into_iter().try_for_each(|d| {
                    let hash = || {
                        // Smaller pieces are not worth sharing between cores.
                        if d.len() > 256 << 10 {
                            hasher.update_rayon(&d)
                        } else {
                            hasher.update(&d)
                        };
                    };
                    rayon::join(hash, || file.write_all(&d)).1
                })
            });
            let read = self.read_pieces(conn, pieces, old.map(|(_, c)| &c[..]).zip(old_file.as_ref()), f.size - have, tx);
            // A full disk ends both, and is the reason that matters.
            writer.join().expect("no panic").context(store)?;
            read
        })?;
        files::set_file_time(&file, f.mtime);
        drop(file);
        if hasher.finalize().as_bytes() != &hash {
            let _ = std::fs::remove_file(&temp);
            return err(Kind::Checksum, "a file arrived damaged");
        }
        std::fs::rename(&temp, self.staging.path(&hash)).context("cannot store a file there")?;
        self.staging.add([hash]);
        Ok(())
    }
}

pub fn free_space(path: &Path) -> Option<u64> {
    use std::os::windows::ffi::OsStrExt;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut free = 0u64;
    // SAFETY: the path is null-terminated and `free` outlives the call.
    let ok = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut())
    };
    (ok != 0).then_some(free)
}
