//! `probe CASE` (ADR-207): calls `SYS_FS_READ` the way its argument names and exits with what the
//! kernel returned, so the boot suite can check each refusal. Not seeded; embedded by the boot
//! suite only.
#![no_std]
#![no_main]

mod mem;
mod sys;

/// In `.data` (ADR-211): a name a program passes must live in its first code page, its stack or
/// its data page, and a `&[u8]` constant would sit in `.rodata`, which is code.
static mut NOTE: [u8; 4] = *b"note";

/// How long the `nap` case sleeps: ten of the longest timer slice, so spinning it would show.
const NAP_NS: u64 = 80_000_000;

/// The entry point the kernel jumps to.
///
/// # Safety
/// Only the kernel calls this, with `args` pointing at `len` readable bytes (ADR-206).
#[no_mangle]
#[link_section = ".text._start"]
pub unsafe extern "C" fn _start(args: *const u8, len: usize) -> ! {
    // SAFETY: the kernel placed `len` argument bytes at `args`, on this program's stack page.
    let case = unsafe { core::slice::from_raw_parts(args, len) };
    let code_page = (_start as *const () as u64) & !0xfff;
    let mut buf = [0u8; 64];
    let stack_buf = buf.as_mut_ptr() as u64;
    // SAFETY: single-threaded program; nothing else touches this global.
    let name = core::ptr::addr_of!(NOTE) as u64;
    let r = match case {
        // A good read: `note` into a stack buffer; prints what arrived.
        b"read" => {
            let r = sys::read_raw(name, 4, stack_buf, 64);
            if r != u64::MAX {
                let _ = sys::write(&buf[..(r as usize).min(64)]);
            }
            r
        }
        // A buffer in the program's own read+execute code page.
        b"codebuf" => sys::read_raw(name, 4, code_page + 0x800, 16),
        // A name straddling the code and stack pages.
        b"straddle" => sys::read_raw(code_page + 0xffe, 4, stack_buf, 16),
        // A name outside both pages.
        b"outside" => sys::read_raw(0x1000, 4, stack_buf, 16),
        // No name at all.
        b"noname" => sys::read_raw(name, 0, stack_buf, 16),
        // A buffer running past the stack page's end.
        b"pastend" => sys::read_raw(name, 4, stack_buf, 0x2000),
        // Writes (ADR-286): `note` replaced from the stack, then what the kernel must refuse: an
        // object nobody named, bytes in the code page, bytes past the stack, more than one write
        // may carry, and a machine record.
        b"write" => {
            buf[..9].copy_from_slice(b"new words");
            sys::write_object_raw(name, 4, stack_buf, 9)
        }
        b"unnamed" => {
            buf[..5].copy_from_slice(b"other");
            sys::write_object_raw(stack_buf, 5, stack_buf, 5)
        }
        b"codesrc" => sys::write_object_raw(name, 4, code_page, 16),
        b"srcpast" => sys::write_object_raw(name, 4, stack_buf, 0x2000),
        b"toolong" => sys::write_object_raw(name, 4, stack_buf, 0x10_0000),
        b"private .users" => {
            buf[..6].copy_from_slice(b".users");
            sys::write_object_raw(stack_buf, 6, stack_buf, 6)
        }
        // Walks (ADR-292) the kernel must refuse: a buffer in the code page, one too small for a
        // name, one past the stack, a name outside every page, and one longer than a name.
        b"listcode" => sys::list_raw(name, 0, code_page + 0x800, 40),
        b"listshort" => sys::list_raw(name, 0, stack_buf, 39),
        b"listpast" => sys::list_raw(name, 0, stack_buf, 0x2000),
        b"listoutside" => sys::list_raw(0x1000, 4, stack_buf, 64),
        b"listlong" => sys::list_raw(stack_buf, 41, stack_buf, 64),
        // The served path allocates nothing per read (ADR-086 storm discipline).
        b"loop16" => reads(16, name, stack_buf),
        b"loop256" => reads(256, name, stack_buf),
        // Sleep (ADR-287): 1 when the clock moved at least as far as was asked.
        b"nap" => {
            let t0 = sys::clock_ns();
            sys::sleep_ns(NAP_NS);
            u64::from(sys::clock_ns() - t0 >= NAP_NS)
        }
        // A sleep longer than any run waits for.
        b"sleepever" => {
            sys::sleep_ns(u64::MAX);
            0
        }
        _ => 7,
    };
    sys::exit(r)
}

/// `count` good reads of `note`; the last one's result.
fn reads(count: u32, name: u64, buf: u64) -> u64 {
    let mut r = 0;
    for _ in 0..count {
        r = sys::read_raw(name, 4, buf, 64);
    }
    r
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    sys::exit(u64::MAX)
}
