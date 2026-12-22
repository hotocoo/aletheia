//! `tally` (ADR-292): walk the namespace and say how many objects it holds, and how many bytes.
#![no_std]
#![no_main]

mod mem;
mod sys;

/// `tally: ` + two 20-digit numbers + the words between them.
const LINE: usize = 80;

/// The entry point the kernel jumps to.
#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start(_args: *const u8, _len: usize) -> ! {
    let mut name = [0u8; sys::MAX_NAME];
    let (mut len, mut objects, mut bytes) = (0, 0u64, 0u64);
    loop {
        match sys::next_object(&mut name, len) {
            Ok(Some((next, size))) => {
                len = next;
                objects += 1;
                bytes += size;
            }
            Ok(None) => break,
            Err(()) => {
                let _ = sys::write(b"tally: refused\n");
                sys::exit(u64::MAX)
            }
        }
    }
    let mut line = [0u8; LINE];
    let mut at = 0;
    put(&mut line, &mut at, b"tally: ");
    number(&mut line, &mut at, objects);
    put(&mut line, &mut at, b" object(s), ");
    number(&mut line, &mut at, bytes);
    put(&mut line, &mut at, b" byte(s)\n");
    let _ = sys::write(&line[..at]);
    sys::exit(objects)
}

fn put(line: &mut [u8; LINE], at: &mut usize, text: &[u8]) {
    for &b in text {
        line[*at] = b;
        *at += 1;
    }
}

fn number(line: &mut [u8; LINE], at: &mut usize, mut n: u64) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    loop {
        i -= 1;
        digits[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    put(line, at, &digits[i..]);
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    sys::exit(u64::MAX)
}
