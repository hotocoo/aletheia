//! `sort NAME` (ADR-286): sort the lines of an object and write it back, whole or not at all.
//! With no name, after a `|`, it sorts its input and prints it (ADR-314).
#![no_std]
#![no_main]

mod mem;
mod sys;

/// Largest object it sorts, and most lines; a larger one is refused, never cut. One page, because
/// a buffer the kernel reads an object into must lie in one (ADR-214).
const MAX_BYTES: usize = 4096;
const MAX_LINES: usize = 1024;

#[repr(align(4096))]
struct Page([u8; MAX_BYTES]);

static mut IN: Page = Page([0; MAX_BYTES]);
static mut OUT: Page = Page([0; MAX_BYTES]);
/// Where each line starts and ends in `IN`, without its newline.
static mut LINES: [(u16, u16); MAX_LINES] = [(0, 0); MAX_LINES];

fn say(text: &[u8], status: u64) -> ! {
    let _ = sys::write(text);
    sys::exit(status)
}

/// The whole of this run's input, which must fit `buf`; a run handed none is a usage error.
fn read_all(buf: &mut [u8]) -> usize {
    let mut size = 0;
    loop {
        match sys::read_input(&mut buf[size..]) {
            Ok(0) => return size,
            Ok(n) => size += n,
            Err(()) => say(b"usage: sort NAME\n", 1),
        }
        if size == buf.len() {
            say(b"sort: input larger than one page\n", 2);
        }
    }
}

/// The entry point the kernel jumps to.
///
/// # Safety
/// Only the kernel calls this, with `args` pointing at `len` readable bytes (ADR-206).
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(args: *const u8, len: usize) -> ! {
    // SAFETY: the kernel placed `len` argument bytes at `args`, on this program's stack page.
    let name = unsafe { core::slice::from_raw_parts(args, len) };
    // SAFETY: single-threaded program; nothing else touches these globals.
    let (input, output, lines) = unsafe {
        (
            &mut (*core::ptr::addr_of_mut!(IN)).0,
            &mut (*core::ptr::addr_of_mut!(OUT)).0,
            &mut *core::ptr::addr_of_mut!(LINES),
        )
    };
    let size = if name.is_empty() {
        read_all(input)
    } else {
        match sys::read(name, input) {
            Ok(n) if n <= MAX_BYTES => n,
            Ok(_) => say(b"sort: larger than one page, left as it was\n", 2),
            Err(()) => say(b"sort: no such object\n", 2),
        }
    };
    let text = &input[..size];
    let mut count = 0;
    let mut start = 0;
    while start < size {
        let end = text[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(size, |n| start + n);
        if count == MAX_LINES {
            say(b"sort: too many lines, left as it was\n", 3);
        }
        lines[count] = (start as u16, end as u16);
        count += 1;
        start = end + 1;
    }
    let lines = &mut lines[..count];
    let line = |&(a, b): &(u16, u16)| &text[a as usize..b as usize];
    lines.sort_unstable_by(|a, b| line(a).cmp(line(b)));
    let mut at = 0;
    for (i, l) in lines.iter().enumerate() {
        let l = line(l);
        if i > 0 {
            output[at] = b'\n';
            at += 1;
        }
        output[at..at + l.len()].copy_from_slice(l);
        at += l.len();
    }
    if text.last() == Some(&b'\n') {
        output[at] = b'\n';
        at += 1;
    }
    if name.is_empty() {
        let _ = sys::write(&output[..at]);
        sys::exit(count as u64);
    }
    match sys::write_object(name, &output[..at]) {
        Ok(()) => sys::exit(count as u64),
        Err(()) => say(b"sort: not allowed to write that object\n", 4),
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    sys::exit(u64::MAX)
}
