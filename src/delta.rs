//! Finds the parts of a large file that the other PC already has.
//!
//! Both versions are cut where their content says so, not at fixed positions.
//! Adding a byte at the start therefore only changes the first piece.

use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::os::windows::fs::FileExt;
use std::path::Path;

type Id = [u8; 16];

/// Describes the version the other PC has.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sketch {
    /// Usual size of a piece, as a power of two.
    bits: u32,
    ids: Vec<Id>,
}

/// How to build the new version, from start to end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Piece {
    /// Pieces of the old version: the first one, and how many.
    Old(u32, u32),
    /// This many new bytes follow.
    New(u64),
}

/// Start and length.
pub type Range = (u64, u64);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cut {
    pub start: u64,
    pub len: u64,
    id: Id,
}

/// Cut and identified on one core each.
const SEGMENT: u64 = 8 << 20;

const fn table() -> [u64; 256] {
    let (mut t, mut i, mut x) = ([0u64; 256], 0, 0u64);
    while i < 256 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        t[i] = z ^ (z >> 31);
        i += 1;
    }
    t
}

static TABLE: [u64; 256] = table();

/// Length of the first piece. The last 64 bytes before a cut decide its place.
fn first(data: &[u8], bits: u32) -> usize {
    let (least, most) = (1usize << (bits - 2), 1usize << (bits + 2));
    if data.len() <= least {
        return data.len();
    }
    let end = data.len().min(most);
    let mut h = 0u64;
    for (i, b) in data[least..end].iter().enumerate() {
        h = (h << 1).wrapping_add(TABLE[usize::from(*b)]);
        if h >> (64 - bits) == 0 {
            return least + i + 1;
        }
    }
    end
}

fn id(data: &[u8]) -> Id {
    *blake3::hash(data).as_bytes().first_chunk().expect("long enough")
}

pub fn read_at(file: &std::fs::File, mut at: u64, mut buf: &mut [u8]) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.seek_read(buf, at)?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        at += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

fn cuts(path: &Path, from: u64, size: u64, bits: u32) -> std::io::Result<Vec<Cut>> {
    let file = std::fs::File::open(path)?;
    let starts: Vec<u64> = (from..size).step_by(SEGMENT as usize).collect();
    let parts: std::io::Result<Vec<Vec<Cut>>> = starts
        .into_par_iter()
        .map(|start| {
            let mut data = vec![0u8; SEGMENT.min(size - start) as usize];
            read_at(&file, start, &mut data)?;
            let (mut list, mut at) = (vec![], 0);
            while at < data.len() {
                let len = first(&data[at..], bits);
                list.push(Cut { start: start + at as u64, len: len as u64, id: id(&data[at..at + len]) });
                at += len;
            }
            Ok(list)
        })
        .collect();
    Ok(parts?.concat())
}

/// Describes the old version of a file, and says where its pieces are.
pub fn sketch(path: &Path, size: u64) -> std::io::Result<(Sketch, Vec<Cut>)> {
    // About 8,000 pieces, between 16 KB and 1 MB each.
    let bits = (size / 8192).max(1).ilog2().clamp(14, 20);
    let cuts = cuts(path, 0, size, bits)?;
    Ok((Sketch { bits, ids: cuts.iter().map(|c| c.id).collect() }, cuts))
}

/// Works out how to build this file from `from` on. Returns the pieces, and
/// which bytes have to be sent.
pub fn pieces(path: &Path, from: u64, size: u64, old: &Sketch) -> std::io::Result<(Vec<Piece>, Vec<Range>)> {
    let bits = old.bits.clamp(14, 20);
    let mut known: HashMap<&Id, u32> = HashMap::with_capacity(old.ids.len());
    for (i, id) in old.ids.iter().enumerate() {
        known.entry(id).or_insert(i as u32);
    }
    let (mut pieces, mut send): (Vec<Piece>, Vec<Range>) = (vec![], vec![]);
    for c in cuts(path, from, size, bits)? {
        // Continuing where the last piece ended keeps the list short.
        if let Some(Piece::Old(first, count)) = pieces.last_mut()
            && old.ids.get((*first + *count) as usize) == Some(&c.id)
        {
            *count += 1;
            continue;
        }
        match (known.get(&c.id), pieces.last_mut()) {
            (Some(i), _) => pieces.push(Piece::Old(*i, 1)),
            (None, Some(Piece::New(len))) => {
                *len += c.len;
                send.last_mut().expect("added together").1 += c.len;
            }
            (None, _) => {
                pieces.push(Piece::New(c.len));
                send.push((c.start, c.len));
            }
        }
    }
    Ok((pieces, send))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noise(len: usize) -> Vec<u8> {
        let mut x = 7u64;
        std::iter::repeat_with(|| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (x >> 40) as u8
        })
        .take(len)
        .collect()
    }

    /// Rebuilds the new version the way the other PC would. Returns the bytes sent.
    fn rebuild(old: &[u8], new: &[u8], from: usize) -> u64 {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::write(&a, old).unwrap();
        std::fs::write(&b, new).unwrap();
        let (sketch, cuts) = sketch(&a, old.len() as u64).unwrap();
        let (pieces, send) = pieces(&b, from as u64, new.len() as u64, &sketch).unwrap();
        let (mut out, mut send_left) = (new[..from].to_vec(), send.iter());
        for p in &pieces {
            match p {
                Piece::Old(first, count) => {
                    for c in &cuts[*first as usize..(*first + *count) as usize] {
                        out.extend_from_slice(&old[c.start as usize..(c.start + c.len) as usize]);
                    }
                }
                Piece::New(len) => {
                    let (at, n) = send_left.next().unwrap();
                    assert_eq!(n, len);
                    out.extend_from_slice(&new[*at as usize..(at + n) as usize]);
                }
            }
        }
        assert!(out == new && send_left.next().is_none());
        send.iter().map(|(_, n)| n).sum()
    }

    #[test]
    fn only_changed_pieces_are_sent() {
        let old = noise(20_000_000);
        assert_eq!(rebuild(&old, &old, 0), 0);
        let mut edited = old.clone();
        edited[9_000_000] ^= 1;
        assert!(rebuild(&old, &edited, 0) < 200_000);
        let shifted = [b"new start".as_slice(), &old].concat();
        assert!(rebuild(&old, &shifted, 0) < 1_000_000);
        assert!(rebuild(&old, &old[5_000_000..], 0) < 1_000_000);
        // The start arrived before an interruption.
        assert!(rebuild(&old, &edited, 3_333_333) < 400_000);
    }

    #[test]
    fn unrelated_and_repetitive_files_work() {
        let old = noise(3_000_000);
        let other: Vec<u8> = old.iter().map(|b| b.wrapping_mul(3).wrapping_add(1)).collect();
        assert_eq!(rebuild(&old, &other, 0), 3_000_000);
        assert!(rebuild(&vec![0; 9_000_000], &vec![0; 12_000_000], 0) < 1_000_000);
        rebuild(&old, &[], 0);
        rebuild(&old, b"x", 0);
    }
}
