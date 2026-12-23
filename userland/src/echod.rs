//! `echod :PORT` (ADR-309): serve the port, answer each peer's first line with `echod: ` and that
//! line, and close. The line `quit` ends it, with the number of lines answered as its status.
#![no_std]
#![no_main]

mod mem;
mod sys;

/// What an answer starts with.
const PREFIX: &[u8] = b"echod: ";
/// Room for the prefix and one line with its newline; a longer line is answered cut.
const LINE: usize = 256;
/// The line that ends the program.
const QUIT: &[u8] = b"quit\n";

/// The entry point the kernel jumps to.
///
/// # Safety
/// Only the kernel calls this, with `args` pointing at `len` readable bytes (ADR-206).
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(args: *const u8, len: usize) -> ! {
    // SAFETY: the kernel enters a program with its arguments' address and length (ADR-206).
    let args = unsafe { core::slice::from_raw_parts(args, len) };
    let Some(port) = args.strip_prefix(b":").and_then(number) else {
        fail(b"usage: echod :PORT\n")
    };
    if sys::listen(port).is_err() {
        fail(b"echod: listening refused\n")
    }
    let mut buf = [0u8; LINE];
    buf[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut answered = 0;
    loop {
        if sys::accept().is_err() {
            fail(b"echod: the port is gone\n")
        }
        // Up to the first line end, the peer's close, or a full buffer. A peer that resets is
        // dropped, never the server.
        let mut end = PREFIX.len();
        while end < LINE && !buf[PREFIX.len()..end].contains(&b'\n') {
            match sys::recv(&mut buf[end..]) {
                Ok(0) | Err(()) => break,
                Ok(got) => end += got,
            }
        }
        if end == PREFIX.len() {
            continue;
        }
        let mut sent = 0;
        while sent < end {
            match sys::send(&buf[sent..end]) {
                Ok(took) => sent += took,
                Err(()) => break,
            }
        }
        answered += 1;
        if &buf[PREFIX.len()..end] == QUIT {
            sys::exit(answered)
        }
    }
}

/// A port: decimal digits.
fn number(digits: &[u8]) -> Option<u16> {
    if digits.is_empty() {
        return None;
    }
    let n = digits.iter().try_fold(0u32, |n, &b| {
        let d = (b as char).to_digit(10)?;
        n.checked_mul(10)?.checked_add(d)
    })?;
    u16::try_from(n).ok()
}

fn fail(why: &[u8]) -> ! {
    let _ = sys::write(why);
    sys::exit(u64::MAX)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    sys::exit(u64::MAX)
}
