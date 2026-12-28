//! Pairing and encryption for phones.
//!
//! A phone opens a page over plain HTTP, so TLS cannot protect it. SPAKE2 turns
//! the 6-digit code into a strong key, and everything after that is encrypted
//! and signed with it. The PC uses this as a library, and the page as WebAssembly.

use chacha20poly1305::aead::AeadInPlace;
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
use rand_core::{CryptoRng, Error, RngCore};
use spake2::{Ed25519Group, Identity, Password, Spake2};

#[cfg(target_arch = "wasm32")]
mod page;

pub const SESSION: usize = 16;
pub const COUNTER: usize = 4;
pub const TAG: usize = 16;
/// Before the content of every request: the session, then the message number.
pub const HEAD: usize = SESSION + COUNTER;

/// Random numbers from a seed, because a page has no other source for Rust.
struct Seeded(blake3::OutputReader);

impl Seeded {
    fn new(seed: &[u8; 32]) -> Seeded {
        Seeded(blake3::Hasher::new_derive_key("pcsend 2026 phone random v1").update(seed).finalize_xof())
    }
}

impl RngCore for Seeded {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0; 4];
        self.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }
    fn next_u64(&mut self) -> u64 {
        let mut b = [0; 8];
        self.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }
    fn fill_bytes(&mut self, out: &mut [u8]) {
        self.0.fill(out);
    }
    fn try_fill_bytes(&mut self, out: &mut [u8]) -> Result<(), Error> {
        self.fill_bytes(out);
        Ok(())
    }
}

impl CryptoRng for Seeded {}

struct Keys {
    to_pc: ChaCha20Poly1305,
    to_phone: ChaCha20Poly1305,
    phone_proof: blake3::Hash,
    pc_proof: blake3::Hash,
}

impl Keys {
    fn new(shared: &[u8]) -> Keys {
        let key = |what: &str| blake3::derive_key(what, shared);
        Keys {
            to_pc: ChaCha20Poly1305::new(&key("pcsend 2026 phone to pc v1").into()),
            to_phone: ChaCha20Poly1305::new(&key("pcsend 2026 pc to phone v1").into()),
            phone_proof: key("pcsend 2026 phone proof v1").into(),
            pc_proof: key("pcsend 2026 pc proof v1").into(),
        }
    }
}

fn nonce(counter: u32) -> chacha20poly1305::Nonce {
    let mut n = [0; 12];
    n[..COUNTER].copy_from_slice(&counter.to_le_bytes());
    n.into()
}

fn seal(key: &ChaCha20Poly1305, counter: u32, head: &[u8], data: &mut [u8]) -> Option<[u8; TAG]> {
    key.encrypt_in_place_detached(&nonce(counter), head, data).ok().map(Into::into)
}

fn open(key: &ChaCha20Poly1305, counter: u32, head: &[u8], data: &mut [u8], tag: &[u8]) -> bool {
    tag.len() == TAG && key.decrypt_in_place_detached(&nonce(counter), head, data, tag.into()).is_ok()
}

fn names() -> (Identity, Identity) {
    (Identity::new(b"pcsend phone"), Identity::new(b"pcsend pc"))
}

/// The PC's half of pairing, until the phone proves that it has the code.
pub struct Pending(Keys);

/// Answers a phone. Nothing here says whether its code was right.
pub fn answer(code: &str, seed: &[u8; 32], phone: &[u8]) -> Option<(Pending, Vec<u8>)> {
    let (a, b) = names();
    let (state, mine) = Spake2::<Ed25519Group>::start_b_with_rng(&Password::new(code), &a, &b, Seeded::new(seed));
    Some((Pending(Keys::new(&state.finish(phone).ok()?)), mine))
}

impl Pending {
    /// The session, and the PC's own proof, if the phone had the right code.
    pub fn check(self, proof: &[u8; 32]) -> Option<(Session, [u8; 32])> {
        // Comparing hashes takes the same time wherever they differ.
        let good = self.0.phone_proof == blake3::Hash::from(*proof);
        let mine = *self.0.pc_proof.as_bytes();
        good.then_some((Session { keys: self.0, newest: 0, seen: 0 }, mine))
    }
}

/// A paired phone, on the PC.
pub struct Session {
    keys: Keys,
    newest: u32,
    /// Which of the last 64 message numbers were used. Pieces can overtake each other.
    seen: u64,
}

impl Session {
    /// Opens a request in place and returns its number and content. Each one works once.
    pub fn open<'a>(&mut self, request: &'a mut [u8]) -> Option<(u32, &'a [u8])> {
        if request.len() < HEAD + TAG {
            return None;
        }
        let counter = u32::from_le_bytes(request[SESSION..HEAD].try_into().ok()?);
        let old = self.newest.saturating_sub(counter);
        if counter == 0 || old >= 64 || (counter <= self.newest && self.seen >> old & 1 == 1) {
            return None;
        }
        let (head, rest) = request.split_at_mut(HEAD);
        let (data, tag) = rest.split_at_mut(rest.len() - TAG);
        if !open(&self.keys.to_pc, counter, head, data, tag) {
            return None;
        }
        // Only a genuine message may move the window.
        if counter > self.newest {
            self.seen = self.seen.checked_shl(counter - self.newest).unwrap_or(0);
            self.newest = counter;
        }
        self.seen |= 1 << (self.newest - counter);
        Some((counter, data))
    }

    /// Encrypts the reply to a request that was opened. Call it once for each.
    pub fn reply(&self, counter: u32, mut data: Vec<u8>) -> Vec<u8> {
        let tag = seal(&self.keys.to_phone, counter, b"", &mut data).expect("replies are short");
        data.extend(tag);
        data
    }
}

/// The phone's half.
pub struct Phone {
    state: Option<Spake2<Ed25519Group>>,
    keys: Option<Keys>,
    counter: u32,
}

impl Phone {
    pub fn start(code: &str, seed: &[u8; 32]) -> (Phone, Vec<u8>) {
        let (a, b) = names();
        let (state, mine) = Spake2::<Ed25519Group>::start_a_with_rng(&Password::new(code), &a, &b, Seeded::new(seed));
        (Phone { state: Some(state), keys: None, counter: 0 }, mine)
    }

    /// Takes the PC's answer and returns the proof to send back.
    pub fn finish(&mut self, pc: &[u8]) -> Option<[u8; 32]> {
        let keys = Keys::new(&self.state.take()?.finish(pc).ok()?);
        let proof = *keys.phone_proof.as_bytes();
        self.keys = Some(keys);
        Some(proof)
    }

    /// True if the PC had the same code.
    pub fn check(&self, proof: &[u8; 32]) -> bool {
        self.keys.as_ref().is_some_and(|k| k.pc_proof == blake3::Hash::from(*proof))
    }

    /// Encrypts a request in place. It starts with the session and ends with room for the tag.
    pub fn seal(&mut self, request: &mut [u8]) -> Option<u32> {
        let keys = self.keys.as_ref()?;
        if request.len() < HEAD + TAG {
            return None;
        }
        // A number is never used twice, also after an error.
        self.counter = self.counter.checked_add(1)?;
        request[SESSION..HEAD].copy_from_slice(&self.counter.to_le_bytes());
        let (head, rest) = request.split_at_mut(HEAD);
        let (data, room) = rest.split_at_mut(rest.len() - TAG);
        room.copy_from_slice(&seal(&keys.to_pc, self.counter, head, data)?);
        Some(self.counter)
    }

    /// Opens the reply to request `counter` in place.
    pub fn open<'a>(&self, counter: u32, reply: &'a mut [u8]) -> Option<&'a [u8]> {
        let at = reply.len().checked_sub(TAG)?;
        let (data, tag) = reply.split_at_mut(at);
        open(&self.keys.as_ref()?.to_phone, counter, b"", data, tag).then_some(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(phone_code: &str) -> (Phone, Option<Session>) {
        let (mut phone, hello) = Phone::start(phone_code, &[1; 32]);
        let (pending, reply) = answer("482913", &[2; 32], &hello).unwrap();
        let proof = phone.finish(&reply).unwrap();
        let session = pending.check(&proof).map(|(session, proof)| {
            assert!(phone.check(&proof));
            session
        });
        (phone, session)
    }

    fn request(phone: &mut Phone, text: &[u8]) -> Vec<u8> {
        let mut r = [&[7; SESSION][..], &[0; COUNTER], text, &[0; TAG]].concat();
        phone.seal(&mut r).unwrap();
        r
    }

    #[test]
    fn only_the_right_code_pairs() {
        assert!(pair("482913").1.is_some());
        assert!(pair("482914").1.is_none());
        assert!(answer("482913", &[2; 32], b"nonsense").is_none());
    }

    #[test]
    fn messages_work_once_and_only_unchanged() {
        let (mut phone, session) = pair("482913");
        let mut pc = session.unwrap();
        let first = request(&mut phone, b"hello");
        assert!(!first.windows(5).any(|w| w == b"hello"));
        // Any changed byte is noticed, also in the part that is not encrypted.
        for i in 0..first.len() {
            let mut bad = first.clone();
            bad[i] ^= 1;
            assert!(pc.open(&mut bad).is_none(), "byte {i}");
        }
        let (n, text) = pc.open(&mut first.clone()).map(|(n, t)| (n, t.to_vec())).unwrap();
        assert_eq!((n, text.as_slice()), (1, &b"hello"[..]));
        assert!(pc.open(&mut first.clone()).is_none(), "the same again");

        let mut reply = pc.reply(n, b"hi".to_vec());
        assert!(phone.open(2, &mut reply.clone()).is_none(), "the reply to something else");
        assert_eq!(phone.open(1, &mut reply).unwrap(), b"hi");
    }

    #[test]
    fn pieces_can_overtake_each_other() {
        let (mut phone, session) = pair("482913");
        let mut pc = session.unwrap();
        let mut all: Vec<_> = (0..100).map(|_| request(&mut phone, b"x")).collect();
        assert!(pc.open(&mut all[2].clone()).is_some());
        assert!(pc.open(&mut all[0].clone()).is_some());
        assert!(pc.open(&mut all[0]).is_none() && pc.open(&mut all[2]).is_none());
        assert!(pc.open(&mut all[99].clone()).is_some());
        assert!(pc.open(&mut all[99]).is_none());
        assert!(pc.open(&mut all[36]).is_some(), "63 behind");
        assert!(pc.open(&mut all[1]).is_none(), "too old");
    }

    #[test]
    fn short_messages_are_refused() {
        let (_, session) = pair("482913");
        let mut pc = session.unwrap();
        (0..HEAD + TAG).for_each(|n| assert!(pc.open(&mut vec![0; n]).is_none()));
    }
}
