//! `dial ADDR:PORT TEXT` (ADR-301): send TEXT and a newline to the peer and print what it answers
//! until it closes. The exit status is the number of bytes received.
#![no_std]
#![no_main]

mod addr;
mod mem;
mod sys;

use addr::address;

/// Room for the text and its newline, and for one piece of the answer.
const PIECE: usize = 256;

/// The entry point the kernel jumps to.
///
/// # Safety
/// Only the kernel calls this, with `args` pointing at `len` readable bytes (ADR-206).
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(args: *const u8, len: usize) -> ! {
    // SAFETY: the kernel enters a program with its arguments' address and length (ADR-206).
    let args = unsafe { core::slice::from_raw_parts(args, len) };
    let (to, text) = match args.iter().position(|&b| b == b' ') {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &[][..]),
    };
    let Some((ip, port)) = address(to) else {
        fail(b"usage: dial ADDR:PORT TEXT\n")
    };
    if sys::connect(ip, port).is_err() {
        fail(b"dial: connection refused\n")
    }
    let mut buf = [0u8; PIECE];
    let n = text.len().min(PIECE - 1);
    buf[..n].copy_from_slice(&text[..n]);
    buf[n] = b'\n';
    let mut sent = 0;
    while sent <= n {
        match sys::send(&buf[sent..=n]) {
            Ok(took) => sent += took,
            Err(()) => fail(b"dial: the connection ended\n"),
        }
    }
    let mut total = 0;
    loop {
        match sys::recv(&mut buf) {
            Ok(0) => sys::exit(total),
            Ok(got) => {
                total += got as u64;
                let _ = sys::write(&buf[..got]);
            }
            Err(()) => fail(b"dial: the connection ended\n"),
        }
    }
}

fn fail(why: &[u8]) -> ! {
    let _ = sys::write(why);
    sys::exit(u64::MAX)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    sys::exit(u64::MAX)
}
