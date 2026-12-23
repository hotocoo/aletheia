//! The Aletheia syscall ABI, as a program sees it (ADR-205). Numbers from `kernel_core::syscall`.
//! Every program includes this module and uses part of it.
#![allow(dead_code)]

pub const SYS_EXIT: u64 = 3;
pub const SYS_FS_READ: u64 = 8;
pub const SYS_FS_WRITE: u64 = 9;
pub const SYS_FS_LIST: u64 = 10;
pub const SYS_WRITE_CONSOLE: u64 = 12;
pub const SYS_PRESENT: u64 = 13;
pub const SYS_POLL_INPUT: u64 = 14;
pub const SYS_CLOCK: u64 = 15;
pub const SYS_BRK: u64 = 16;
pub const SYS_SLEEP: u64 = 17;
pub const SYS_NET_CONNECT: u64 = 18;
pub const SYS_NET_SEND: u64 = 19;
pub const SYS_NET_RECV: u64 = 20;
pub const SYS_NET_LISTEN: u64 = 21;
pub const SYS_NET_ACCEPT: u64 = 22;
pub const SYS_UDP_SEND: u64 = 23;
pub const SYS_UDP_RECV: u64 = 24;
pub const SYS_READ_INPUT: u64 = 25;

#[cfg(target_arch = "aarch64")]
unsafe fn syscall2(num: u64, a0: u64, a1: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("svc #0", in("x8") num, inlateout("x0") a0 => ret, in("x1") a1, options(nostack));
    ret
}

#[cfg(target_arch = "riscv64")]
unsafe fn syscall2(num: u64, a0: u64, a1: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("ecall", in("a7") num, inlateout("a0") a0 => ret, in("a1") a1, options(nostack));
    ret
}

#[cfg(target_arch = "x86_64")]
unsafe fn syscall2(num: u64, a0: u64, a1: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("int 0x80", inlateout("rax") num => ret, in("rdi") a0, in("rsi") a1, options(nostack));
    ret
}

#[cfg(target_arch = "aarch64")]
unsafe fn syscall4(num: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("svc #0", in("x8") num, inlateout("x0") a0 => ret, in("x1") a1, in("x2") a2, in("x3") a3, options(nostack));
    ret
}

#[cfg(target_arch = "riscv64")]
unsafe fn syscall4(num: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("ecall", in("a7") num, inlateout("a0") a0 => ret, in("a1") a1, in("a2") a2, in("a3") a3, options(nostack));
    ret
}

#[cfg(target_arch = "x86_64")]
unsafe fn syscall4(num: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    core::arch::asm!("int 0x80", inlateout("rax") num => ret, in("rdi") a0, in("rsi") a1, in("rdx") a2, in("r10") a3, options(nostack));
    ret
}

/// The raw `SYS_FS_READ` (ADR-207): for programs that probe the kernel's refusals on purpose.
pub fn read_raw(name: u64, name_len: u64, buf: u64, buf_len: u64) -> u64 {
    // SAFETY: the kernel validates all four arguments against this program's own pages.
    unsafe { syscall4(SYS_FS_READ, name, name_len, buf, buf_len) }
}

/// Read object `name` from the namespace that started this program into `buf`. Returns the
/// object's FULL length: more than `buf.len()` means only `buf.len()` bytes were copied.
pub fn read(name: &[u8], buf: &mut [u8]) -> Result<usize, ()> {
    let r = read_raw(
        name.as_ptr() as u64,
        name.len() as u64,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    );
    if r == u64::MAX {
        Err(())
    } else {
        Ok(r as usize)
    }
}

/// The raw `SYS_FS_WRITE` (ADR-286): for programs that probe the kernel's refusals on purpose.
pub fn write_object_raw(name: u64, name_len: u64, buf: u64, len: u64) -> u64 {
    // SAFETY: as `read_raw`; the kernel only reads what it is pointed at.
    unsafe { syscall4(SYS_FS_WRITE, name, name_len, buf, len) }
}

/// Replace object `name` with `bytes`, whole or not at all. Only an object the operator named on
/// this program's command line can be written; `bytes` must lie on the stack or in writable data.
pub fn write_object(name: &[u8], bytes: &[u8]) -> Result<(), ()> {
    let (n, b) = (name.as_ptr() as u64, bytes.as_ptr() as u64);
    match write_object_raw(n, name.len() as u64, b, bytes.len() as u64) {
        u64::MAX => Err(()),
        _ => Ok(()),
    }
}

/// The raw `SYS_FS_LIST` (ADR-292): for programs that probe the kernel's refusals on purpose.
pub fn list_raw(after: u64, after_len: u64, buf: u64, buf_len: u64) -> u64 {
    // SAFETY: the kernel validates all four arguments against this program's own pages.
    unsafe { syscall4(SYS_FS_LIST, after, after_len, buf, buf_len) }
}

/// Longest object name the namespace holds (`kernel_core::fs::MAX_NAME`).
pub const MAX_NAME: usize = 40;

/// Step a walk of the namespace (ADR-292). `name[..len]` is the name last seen (`len` 0 starts) and
/// receives the next: its length and the object's, or `None` at the end.
pub fn next_object(name: &mut [u8; MAX_NAME], len: usize) -> Result<Option<(usize, u64)>, ()> {
    let at = name.as_mut_ptr() as u64;
    match list_raw(at, len as u64, at, MAX_NAME as u64) {
        u64::MAX => Err(()),
        0 => Ok(None),
        r => Ok(Some(((r & 0xFFFF_FFFF) as usize, r >> 32))),
    }
}

/// Read the next of the input the console handed this run (ADR-314) into `buf`, in the stack or
/// one writable page: the bytes copied, 0 at the end, `Err` when the run was handed none.
pub fn read_input(buf: &mut [u8]) -> Result<usize, ()> {
    // SAFETY: the kernel validates the range against this program's own pages before writing it.
    let r = unsafe { syscall2(SYS_READ_INPUT, buf.as_mut_ptr() as u64, buf.len() as u64) };
    if r == u64::MAX {
        Err(())
    } else {
        Ok(r as usize)
    }
}

/// Write `bytes` to the console that started this program. Returns the bytes the console kept.
pub fn write(bytes: &[u8]) -> Result<usize, ()> {
    // SAFETY: the kernel validates the range against this program's own pages before reading it.
    let r = unsafe { syscall2(SYS_WRITE_CONSOLE, bytes.as_ptr() as u64, bytes.len() as u64) };
    if r == u64::MAX {
        Err(())
    } else {
        Ok(r as usize)
    }
}

/// Show `bits` (a packed one-bit bitmap, LSB first, row-major) as a `width` x `height` frame in
/// this program's desktop window (ADR-215). `bits` must lie in the program's writable data.
pub fn present(bits: &[u8], width: u32, height: u32) -> Result<(), ()> {
    // SAFETY: the kernel validates the range and the size against this program's own pages.
    let r = unsafe {
        syscall4(
            SYS_PRESENT,
            bits.as_ptr() as u64,
            width as u64,
            height as u64,
            0,
        )
    };
    if r == u64::MAX {
        Err(())
    } else {
        Ok(())
    }
}

/// Show `pixels` (one RGB332 byte per pixel, `RRRGGGBB`, row-major) as a `width` x `height`
/// colour frame in this program's desktop window (ADR-218).
pub fn present_rgb332(pixels: &[u8], width: u32, height: u32) -> Result<(), ()> {
    // SAFETY: the kernel validates the range and the size against this program's own pages.
    let r = unsafe {
        syscall4(
            SYS_PRESENT,
            pixels.as_ptr() as u64,
            (1 << 32) | width as u64,
            height as u64,
            0,
        )
    };
    if r == u64::MAX {
        Err(())
    } else {
        Ok(())
    }
}

/// One input event at this program's window (ADR-216, ADR-217).
pub enum Input {
    /// A key, in the console's decoded alphabet.
    Key(u8),
    /// The pointer over the window, in its own coordinates: `held` while the left button is
    /// down, `click` when this event is that button changing.
    Pointer {
        x: u32,
        y: u32,
        held: bool,
        click: bool,
    },
    /// The window lost the keyboard.
    FocusLost,
}

/// The next input event the operator gave this program's window: `Ok(None)` when none is
/// waiting, `Err(())` when the program holds no open window.
pub fn poll_input() -> Result<Option<Input>, ()> {
    // SAFETY: the call takes no pointers; the kernel answers from the program's own window.
    let r = unsafe { syscall2(SYS_POLL_INPUT, 0, 0) };
    Ok(Some(match r {
        u64::MAX => return Err(()),
        0 => return Ok(None),
        0x100..=0x1FF => Input::Key(r as u8),
        _ if r & (1 << 40) != 0 => Input::Pointer {
            x: (r & 0xFFFF) as u32,
            y: ((r >> 16) & 0xFFFF) as u32,
            held: r & (1 << 32) != 0,
            click: r & (1 << 33) != 0,
        },
        _ => Input::FocusLost,
    }))
}

/// Nanoseconds since the machine booted (ADR-222), monotonic.
pub fn clock_ns() -> u64 {
    // SAFETY: the call takes no pointers.
    unsafe { syscall2(SYS_CLOCK, 0, 0) }
}

/// Give up the processor for at least `ns` nanoseconds (ADR-287).
pub fn sleep_ns(ns: u64) {
    // SAFETY: the call takes no pointers.
    unsafe { syscall2(SYS_SLEEP, ns, 0) };
}

/// A network call's "nothing yet" (`kernel_core::progsock::AGAIN`).
const AGAIN: u64 = u64::MAX - 1;

/// Repeat a network call until it has an answer; the kernel puts the program to sleep between
/// tries (ADR-301) and ends it when its sleep budget runs out.
fn settled(num: u64, a0: u64, a1: u64) -> Result<usize, ()> {
    loop {
        // SAFETY: the kernel validates every argument against this program's own pages.
        match unsafe { syscall2(num, a0, a1) } {
            AGAIN => {}
            u64::MAX => return Err(()),
            r => return Ok(r as usize),
        }
    }
}

/// Open this program's one TCP connection. Only the address and port its operator typed on the
/// command line are accepted.
pub fn connect(ip: [u8; 4], port: u16) -> Result<(), ()> {
    settled(SYS_NET_CONNECT, u32::from_be_bytes(ip).into(), port.into()).map(|_| ())
}

/// Send from the stack or writable data, at most 512 bytes a call; the bytes taken.
pub fn send(bytes: &[u8]) -> Result<usize, ()> {
    settled(SYS_NET_SEND, bytes.as_ptr() as u64, bytes.len() as u64)
}

/// Receive into the stack or writable data, at most 512 bytes a call; 0 once the peer has closed.
pub fn recv(buf: &mut [u8]) -> Result<usize, ()> {
    settled(SYS_NET_RECV, buf.as_mut_ptr() as u64, buf.len() as u64)
}

/// Serve `port` (ADR-309). Only the one the operator typed as `:PORT` is accepted.
pub fn listen(port: u16) -> Result<(), ()> {
    settled(SYS_NET_LISTEN, port.into(), 0).map(|_| ())
}

/// Finish with the peer held and wait for the next; [`send`] and [`recv`] then talk to it.
pub fn accept() -> Result<(), ()> {
    settled(SYS_NET_ACCEPT, 0, 0).map(|_| ())
}

/// Send one datagram of 1 to 512 bytes, from the stack or writable data, to the address the
/// operator typed (ADR-327).
pub fn udp_send(bytes: &[u8]) -> Result<(), ()> {
    // SAFETY: the kernel validates the buffer against this program's own pages.
    let r = unsafe { syscall2(SYS_UDP_SEND, bytes.as_ptr() as u64, bytes.len() as u64) };
    if r == bytes.len() as u64 {
        Ok(())
    } else {
        Err(())
    }
}

/// The next datagram from that address, without waiting: its true length, more than `buf` holds
/// when it was cut; `None` when there is none yet, after the sleep the kernel gives.
pub fn udp_recv(buf: &mut [u8]) -> Result<Option<usize>, ()> {
    // SAFETY: the kernel writes only inside the buffer of this program's own pages.
    match unsafe { syscall2(SYS_UDP_RECV, buf.as_mut_ptr() as u64, buf.len() as u64) } {
        AGAIN => Ok(None),
        r if r <= u16::MAX.into() => Ok(Some(r as usize)),
        _ => Err(()),
    }
}

/// Grow writable memory to `top` (ADR-230), in zeroed pages above what the program holds; `0` asks
/// for the current top. Returns the top after the call, or `Err` when refused.
pub fn brk(top: u64) -> Result<u64, ()> {
    // SAFETY: the kernel maps only fresh pages of this program's own, inside its ceiling.
    let r = unsafe { syscall2(SYS_BRK, top, 0) };
    if r == u64::MAX {
        Err(())
    } else {
        Ok(r)
    }
}

/// End this program with `status`.
pub fn exit(status: u64) -> ! {
    // SAFETY: SYS_EXIT never returns to this task.
    unsafe { syscall2(SYS_EXIT, status, 0) };
    loop {
        core::hint::spin_loop();
    }
}
