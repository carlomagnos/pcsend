//! What the page calls. It writes into one buffer, calls a function, and reads the result there.

use crate::{HEAD, Phone, TAG};
use std::cell::RefCell;

#[derive(Default)]
struct State {
    buffer: Vec<u8>,
    phone: Option<Phone>,
}

thread_local!(static STATE: RefCell<State> = RefCell::default());

fn with(f: impl FnOnce(&mut State) -> Option<usize>) -> i32 {
    STATE.with_borrow_mut(|s| f(s).map_or(-1, |n| n as i32))
}

/// Makes room and returns where it is. It can move each time.
#[unsafe(no_mangle)]
pub extern "C" fn buffer(size: usize) -> *mut u8 {
    STATE.with_borrow_mut(|s| {
        s.buffer.resize(size, 0);
        s.buffer.as_mut_ptr()
    })
}

/// In: 32 random bytes and the code. Out: the first message.
#[unsafe(no_mangle)]
pub extern "C" fn start() -> i32 {
    with(|s| {
        let (seed, code) = s.buffer.split_first_chunk::<32>()?;
        let (phone, hello) = Phone::start(std::str::from_utf8(code).ok()?, seed);
        s.phone = Some(phone);
        s.buffer[..hello.len()].copy_from_slice(&hello);
        Some(hello.len())
    })
}

/// In: the PC's answer. Out: the proof.
#[unsafe(no_mangle)]
pub extern "C" fn finish() -> i32 {
    with(|s| {
        let proof = s.phone.as_mut()?.finish(&s.buffer)?;
        s.buffer[..32].copy_from_slice(&proof);
        Some(32)
    })
}

/// In: the PC's proof. Returns 1 if it had the same code.
#[unsafe(no_mangle)]
pub extern "C" fn check() -> i32 {
    with(|s| s.phone.as_ref()?.check(s.buffer.first_chunk()?).then_some(1))
}

/// In: the session, 4 unused bytes, the content and 16 unused bytes. Returns the number of this message.
#[unsafe(no_mangle)]
pub extern "C" fn seal() -> i32 {
    with(|s| {
        debug_assert!(s.buffer.len() >= HEAD + TAG);
        s.phone.as_mut()?.seal(&mut s.buffer).map(|n| n as usize)
    })
}

/// In: a reply. Out: its content.
#[unsafe(no_mangle)]
pub extern "C" fn open(counter: u32) -> i32 {
    with(|s| s.phone.as_ref()?.open(counter, &mut s.buffer).map(<[u8]>::len))
}
