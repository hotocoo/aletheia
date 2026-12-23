//! `query ADDR:PORT TEXT` (ADR-327): send TEXT as one datagram and print the one that answers. The
//! exit status is the answer's length.
#![no_std]
#![no_main]

mod addr;
mod mem;
mod sys;

/// The most one datagram call carries (`kernel_core::progsock::IO_MAX`).
const PIECE: usize = 512;
/// How long it waits for an answer before it gives up: a datagram may simply be lost.
const WAIT_NS: u64 = 5_000_000_000;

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
    // The address is the kernel's grant; the calls name none.
    if addr::address(to).is_none() || text.is_empty() || text.len() > PIECE {
        fail(b"usage: query ADDR:PORT TEXT\n")
    }
    let mut buf = [0u8; PIECE];
    buf[..text.len()].copy_from_slice(text);
    if sys::udp_send(&buf[..text.len()]).is_err() {
        fail(b"query: refused\n")
    }
    let started = sys::clock_ns();
    loop {
        match sys::udp_recv(&mut buf) {
            Ok(Some(got)) => {
                // Said first: the console keeps only so much of a program's output.
                if got > PIECE {
                    let _ = sys::write(b"query: the answer was cut to 512 bytes\n");
                }
                let _ = sys::write(&buf[..got.min(PIECE)]);
                let _ = sys::write(b"\n");
                sys::exit(got as u64)
            }
            Ok(None) if sys::clock_ns().wrapping_sub(started) < WAIT_NS => {}
            Ok(None) => fail(b"query: no answer\n"),
            Err(()) => fail(b"query: the network refused\n"),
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
