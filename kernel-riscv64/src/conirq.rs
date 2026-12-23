//! Interrupt-driven console input on RISC-V (REQ-CON-002, ADR-045).
//!
//! The aarch64 sibling documents the model; the policy — a bounded ring that drops the NEWEST byte
//! and counts what it refused — lives once in `kernel_core::conring`. What is this target's:
//!
//! * **A PLIC, which had no driver before this.** QEMU `virt` puts it at `0x0C00_0000` and wires the
//!   NS16550A to source **10**. Unlike a GIC the PLIC is per-*context*: hart 0's S-mode is context 1,
//!   and enabling a source means setting its bit in that context's enable block, giving it a nonzero
//!   priority, and dropping that context's threshold below it. Miss any one and the line is silent.
//! * **Claim/complete instead of ack/EOI.** Reading the claim register returns the pending source
//!   AND deasserts it; writing the same number back says the handler is done. A claim that is never
//!   completed silently stops all further interrupts on that context.
//! * **Two enable bits above the controller**: `sie.SEIE` (supervisor external) and `sstatus.SIE`.
//!
//! **The UART must be drained before the source is completed, and completed unconditionally.** The
//! NS16550A asserts its line for as long as unread data sits in the receive register, so completing
//! a claim while a byte remains re-asserts immediately — which is fine — but *failing* to complete
//! leaves the context permanently deaf. Every path out of the handler writes the claim back.
//!
//! Concurrency: one core, two parties — the handler produces, the console loop consumes, and the
//! loop clears `sstatus.SIE` around its `pop`. The handler cannot be re-entered: the hardware clears
//! `SIE` on trap entry and nothing sets it before `sret`.
#[cfg(feature = "interactive")]
use core::arch::asm;

use kernel_core::conring::ConsoleRing;

use crate::console;

/// QEMU `virt`: the NS16550A is PLIC source 10.
const UART_SOURCE: u32 = 10;
/// This hart's S-mode PLIC context.
///
/// **Not a constant, and that is the whole point.** QEMU `virt` lays contexts out per hart —
/// `2N` is hart N's M-mode (OpenSBI's) and `2N+1` is its S-mode (ours) — and OpenSBI's boot-hart
/// lottery may hand us ANY hartid, which `boot.s` records in `BOOT_HART`. Hardcoding context 1
/// configured hart 0's context no matter which hart was actually running, so the console worked or
/// went deaf depending on a coin flip inside the firmware: the symptom was a session that answered a
/// couple of commands on one run and nothing at all on the next.
fn context() -> usize {
    extern "C" {
        static BOOT_HART: u64;
    }
    // SAFETY: `BOOT_HART` is written by `_start` before Rust runs and never again.
    let hart = unsafe { core::ptr::read_volatile(core::ptr::addr_of!(BOOT_HART)) } as usize;
    2 * hart + 1
}

const PLIC_BASE: usize = 0x0C00_0000;
#[cfg(feature = "interactive")]
const PLIC_PRIORITY: usize = PLIC_BASE; // + 4 * source
#[cfg(feature = "interactive")]
const PLIC_ENABLE: usize = PLIC_BASE + 0x0000_2000; // + 0x80 * context
const PLIC_THRESHOLD: usize = PLIC_BASE + 0x0020_0000; // + 0x1000 * context
const PLIC_CLAIM: usize = PLIC_THRESHOLD + 4; // same stride as threshold

/// `scause` for a supervisor external interrupt: the interrupt bit plus cause 9.
pub const SCAUSE_S_EXTERNAL: usize = (1 << 63) | 9;

/// Bytes the device has handed us that the console has not read yet.
static mut RING: ConsoleRing = ConsoleRing::new();

/// Whether `init` ran. Until it has, the PLIC never routes source 10 here.
static mut ARMED: bool = false;

#[inline]
fn plic_w32(addr: usize, v: u32) {
    // SAFETY: the PLIC window is identity-mapped Device memory (vm.rs maps the peripheral region).
    unsafe { core::ptr::write_volatile(addr as *mut u32, v) };
}

#[inline]
fn plic_r32(addr: usize) -> u32 {
    // SAFETY: as `plic_w32`.
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}

/// Route the UART's PLIC source to this hart's S-mode context and open the interrupt path above it.
#[cfg(feature = "interactive")]
pub fn init() {
    // A source with priority 0 is never delivered, whatever else is configured.
    plic_w32(PLIC_PRIORITY + 4 * UART_SOURCE as usize, 1);
    let ctx = context();
    let enable = PLIC_ENABLE + 0x80 * ctx + (UART_SOURCE as usize / 32) * 4;
    plic_w32(enable, plic_r32(enable) | (1 << (UART_SOURCE % 32)));
    // Threshold is a strict floor: a source is delivered only if its priority is GREATER than it.
    plic_w32(PLIC_THRESHOLD + 0x1000 * ctx, 0);
    console::rx_interrupt_enable();
    // The persistent block device's source, and the timer that bounds its waits (ADR-261). The
    // timer is cancelled until a wait arms it, so enabling STIE costs nothing idle.
    // SAFETY: written once on the boot path before interrupts are enabled.
    let blk = unsafe { BLK_SOURCE };
    if blk != 0 {
        plic_w32(PLIC_PRIORITY + 4 * blk as usize, 1);
        let en = PLIC_ENABLE + 0x80 * ctx + (blk as usize / 32) * 4;
        plic_w32(en, plic_r32(en) | (1 << (blk % 32)));
        if !crate::desktop::is_live() {
            crate::sbi::set_timer(u64::MAX);
            // SAFETY: setting sie.STIE affects only this hart's interrupt enables.
            unsafe { asm!("csrs sie, {}", in(reg) 1usize << 5, options(nomem, nostack)) };
        }
    }
    // The desktop's tick, if this machine brought a desktop up (ADR-085): `sie.STIE` plus the
    // first armed deadline. A machine with no desktop never enables it and never traps for it.
    if crate::desktop::is_live() {
        // SAFETY: setting sie.STIE affects only this hart's interrupt enables.
        unsafe { asm!("csrs sie, {}", in(reg) 1usize << 5, options(nomem, nostack)) };
        timer_arm();
    }
    // SAFETY: single-core console; the trap vector is installed before this runs.
    unsafe { ARMED = true };
    // SAFETY: setting sie.SEIE and sstatus.SIE only affects this hart's interrupt enables.
    unsafe {
        asm!("csrs sie, {}", in(reg) 1usize << 9, options(nomem, nostack));
        asm!("csrsi sstatus, 2", options(nomem, nostack));
    }
}

/// Mask interrupts for a caller outside this module (the desktop's door, ADR-085), reporting
/// whether they had been enabled.
#[cfg(feature = "interactive")]
pub fn mask_irqs_pub() -> bool {
    mask_irqs()
}

/// Unmask interrupts for a caller outside this module (ADR-085).
#[cfg(feature = "interactive")]
pub fn unmask_irqs_pub() {
    restore_irqs(true);
}

/// `scause` for a supervisor TIMER interrupt: the interrupt bit plus cause 5. It wakes the live
/// desktop's pump (ADR-085); a desktop nobody ticks shows its first frame and nothing after it.
#[cfg(feature = "interactive")]
pub const SCAUSE_S_TIMER: usize = (1 << 63) | 5;

/// QEMU virt's timebase: the `time` CSR counts at 10 MHz.
#[cfg(feature = "interactive")]
const TIMEBASE_HZ: u64 = 10_000_000;

/// Program the next timer interrupt one slice from now, through SBI.
#[cfg(feature = "interactive")]
pub fn timer_arm() {
    let now: u64;
    // SAFETY: reading the `time` CSR is side-effect free.
    unsafe { asm!("csrr {}, time", out(reg) now, options(nomem, nostack)) };
    // One slice of the desktop's refresh, 1 kHz unless the operator chose another (ADR-219).
    crate::sbi::set_timer(now + TIMEBASE_HZ / kernel_core::settings::pump_hz() as u64);
}

/// The desktop's tick, taken from the trap handler: rearm first (so a slow pump cannot silently
/// stop the clock), then pump. Returns whether this cause was ours.
#[cfg(feature = "interactive")]
pub fn on_timer_irq() -> bool {
    if !crate::desktop::is_live() {
        // SAFETY: written once on the boot path before interrupts are enabled.
        if unsafe { BLK_SOURCE } == 0 {
            return false;
        }
        // A block wait's one-shot (ADR-261): cancel it, which also clears the pending bit.
        crate::sbi::set_timer(u64::MAX);
        BLK_BOUND_FIRED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        return true;
    }
    timer_arm();
    crate::desktop::tick_pump();
    true
}

// --- block completions wake the CPU (ADR-261) ---------------------------------------------------------

/// The persistent virtio-blk transport's base and PLIC source, once armed; 0 = polled.
#[cfg(feature = "interactive")]
static mut BLK_BASE: usize = 0;
#[cfg(feature = "interactive")]
static mut BLK_SOURCE: u32 = 0;
#[cfg(feature = "interactive")]
static BLK_IRQS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "interactive")]
static BLK_SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Expiries of a block wait's one-shot, counted by its handler; an edge across one sleep, no verdict.
#[cfg(feature = "interactive")]
static BLK_BOUND_FIRED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// Sleeps the one-shot ended although the device had answered: the dead-interrupt signature.
#[cfg(feature = "interactive")]
static BLK_BOUND_WAKES: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
/// QEMU virt wires virtio-mmio slot `n` (base 0x1000_1000 + 0x1000 n) to PLIC source 1 + n.
#[cfg(feature = "interactive")]
const VIRTIO_MMIO_WINDOW: usize = 0x1000_1000;
#[cfg(feature = "interactive")]
const VIRTIO_MMIO_STRIDE: usize = 0x1000;
#[cfg(feature = "interactive")]
const MMIO_INTERRUPT_STATUS: usize = 0x060;
#[cfg(feature = "interactive")]
const MMIO_INTERRUPT_ACK: usize = 0x064;
/// The one-shot bounding a block sleep: 1/60 s of the 10 MHz timebase.
#[cfg(feature = "interactive")]
const BLK_WAKE_TICKS: u64 = TIMEBASE_HZ / 60;

/// Name the persistent block device's transport so `init` routes its PLIC source here (ADR-261).
#[cfg(feature = "interactive")]
pub fn arm_blk(base: usize) -> bool {
    if !(VIRTIO_MMIO_WINDOW..VIRTIO_MMIO_WINDOW + 8 * VIRTIO_MMIO_STRIDE).contains(&base) {
        return false;
    }
    // SAFETY: single-core boot path, before interrupts are enabled; written once.
    unsafe {
        BLK_BASE = base;
        BLK_SOURCE = 1 + ((base - VIRTIO_MMIO_WINDOW) / VIRTIO_MMIO_STRIDE) as u32;
    }
    true
}

/// (completion interrupts, sleeps, sleeps the bounding timer ended), once armed.
#[cfg(feature = "interactive")]
pub fn blk_stats() -> Option<(u64, u64, u64)> {
    use core::sync::atomic::Ordering::Relaxed;
    // SAFETY: written once on the boot path.
    (unsafe { BLK_SOURCE } != 0).then(|| {
        (
            BLK_IRQS.load(Relaxed),
            BLK_SLEEPS.load(Relaxed),
            BLK_BOUND_WAKES.load(Relaxed),
        )
    })
}

/// The block device's completion wait (ADR-261), the aarch64 shape: spin while interrupts are
/// off; otherwise mask, check `ready`, arm a one-shot unless the desktop already ticks, `wfi`.
#[cfg(feature = "interactive")]
pub fn blk_wait(ready: &dyn Fn() -> bool) {
    let were = mask_irqs();
    // SAFETY: written once before interrupts are first enabled.
    if !were || unsafe { BLK_SOURCE } == 0 {
        restore_irqs(were);
        core::hint::spin_loop();
        return;
    }
    if !ready() {
        use core::sync::atomic::Ordering::Relaxed;
        let (irqs, fired) = (BLK_IRQS.load(Relaxed), BLK_BOUND_FIRED.load(Relaxed));
        if !crate::desktop::is_live() {
            let now: u64;
            // SAFETY: reading the `time` CSR is side-effect free.
            unsafe { asm!("csrr {}, time", out(reg) now, options(nomem, nostack)) };
            crate::sbi::set_timer(now + BLK_WAKE_TICKS);
        }
        BLK_SLEEPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        // SAFETY: a hint with no memory effects; a pending interrupt ends it even with SIE clear.
        unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
        restore_irqs(were);
        if kernel_core::devirq::slept_past_completion(
            BLK_BOUND_FIRED.load(Relaxed) != fired,
            ready,
            irqs,
            || BLK_IRQS.load(Relaxed),
        ) {
            BLK_BOUND_WAKES.fetch_add(1, Relaxed);
        }
        return;
    }
    restore_irqs(were);
}

/// Clear `sstatus.SIE`, returning whether it had been set.
#[cfg(feature = "interactive")]
#[inline]
fn mask_irqs() -> bool {
    let prev: usize;
    // SAFETY: `csrrci` atomically clears the bit and returns the old value; hart-local.
    unsafe { asm!("csrrci {}, sstatus, 2", out(reg) prev, options(nomem, nostack)) };
    prev & 2 != 0
}

#[cfg(feature = "interactive")]
#[inline]
fn restore_irqs(were_enabled: bool) {
    if were_enabled {
        // SAFETY: hart-local interrupt enable.
        unsafe { asm!("csrsi sstatus, 2", options(nomem, nostack)) };
    }
}

/// Take the oldest byte the interrupt collected, or `None`.
#[cfg(feature = "interactive")]
pub fn pop() -> Option<u8> {
    let were = mask_irqs();
    // SAFETY: interrupts are masked and this is the only consumer, so no other reference exists.
    let byte = unsafe { (*core::ptr::addr_of_mut!(RING)).pop() };
    restore_irqs(were);
    byte
}

/// Sleep until an interrupt might have delivered input - and never while input is already waiting
/// (ADR-180). The ring is checked with interrupts MASKED (`sstatus.SIE` clear), and `wfi` still wakes on a pending
/// enabled interrupt with the global enable clear; the IRQ is then taken when they are restored. The old idle ran `wfi` after `pop` had
/// already unmasked, so a byte that landed in between slept in the ring until the NEXT interrupt:
/// the console fuzz saw a prompt never come back, at random lines, on all three CPUs.
#[cfg(feature = "interactive")]
pub fn wait_for_input() {
    let were = mask_irqs();
    // SAFETY: interrupts are masked and this is the only consumer, so no other reference to RING exists.
    let empty = unsafe { (*core::ptr::addr_of!(RING)).is_empty() };
    if empty {
        // SAFETY: a hint with no memory effects; a pending interrupt ends it even with SIE clear.
        unsafe { core::arch::asm!("wfi", options(nomem, nostack, preserves_flags)) };
    }
    restore_irqs(were);
}

/// How many bytes the ring refused because the console could not keep up.
#[cfg(feature = "interactive")]
pub fn dropped() -> u64 {
    let were = mask_irqs();
    // SAFETY: as `pop`.
    let n = unsafe { (*core::ptr::addr_of!(RING)).dropped() };
    restore_irqs(were);
    n
}

/// Handle a supervisor external interrupt. Returns `true` if it was the console's — the trap handler
/// then returns to what it interrupted; `false` means nobody here claims it and the trap stays fatal.
pub fn on_external_irq() -> bool {
    // SAFETY: single-core; ARMED is written once before interrupts are enabled.
    if !unsafe { ARMED } {
        return false;
    }
    let claim_reg = PLIC_CLAIM + 0x1000 * context();
    let source = plic_r32(claim_reg);
    if source == 0 {
        // Nothing pending. Claiming zero owes no completion, and treating it as handled is right:
        // a spurious external interrupt is not a reason to kill the machine.
        return true;
    }
    // The persistent block device completed (ADR-261): acknowledge at the device, count, complete.
    #[cfg(feature = "interactive")]
    // SAFETY: written once on the boot path before interrupts are enabled.
    if source == unsafe { BLK_SOURCE } {
        // SAFETY: BLK_BASE is the mapped virtio-mmio transport `arm_blk` validated.
        unsafe {
            let base = BLK_BASE;
            let st = core::ptr::read_volatile((base + MMIO_INTERRUPT_STATUS) as *const u32);
            core::ptr::write_volatile((base + MMIO_INTERRUPT_ACK) as *mut u32, st);
        }
        BLK_IRQS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
        plic_w32(claim_reg, source);
        return true;
    }
    if source != UART_SOURCE {
        // Complete it so the context is not wedged, but do not pretend it was handled.
        plic_w32(claim_reg, source);
        return false;
    }
    while let Some(b) = console::rx_take() {
        // SAFETY: the handler is the only producer and cannot be re-entered (SIE stays clear until
        // `sret`), so no other reference to RING exists here.
        unsafe {
            (*core::ptr::addr_of_mut!(RING)).push(b);
        }
    }
    plic_w32(claim_reg, source);
    true
}

/// Watch for the operator's Ctrl-C while a blocking run is on (ADR-293).
///
/// SAFETY for all three: the caller is the console's thread with interrupts masked, so the handler
/// cannot reach the ring meanwhile.
pub fn watch_interrupt(on: bool) -> bool {
    // SAFETY: as above.
    unsafe { (*core::ptr::addr_of_mut!(RING)).watch(on) };
    // Only the live console is told: a boot suite's runs have no operator.
    // SAFETY: written once before interrupts are first enabled.
    let told = on && unsafe { ARMED };
    if told {
        crate::kprintln!("{}", kernel_core::jobs::RUNNING_NOTICE);
        // The terminal window is told too (ADR-303).
        #[cfg(feature = "interactive")]
        {
            crate::desktop::term_write(kernel_core::jobs::RUNNING_NOTICE.as_bytes());
            crate::desktop::term_write(b"\n");
        }
    }
    // Whether an operator was told (ADR-328).
    told
}

/// Whether the operator typed Ctrl-C since the run began. The UART is polled here: the run
/// masks every source but the timer.
pub fn interrupt_typed() -> bool {
    while let Some(b) = console::getc() {
        type_byte(b);
    }
    // Nothing else pumps the desktop while a run holds the console (ADR-303): pump it here, and
    // offer the ring what was typed at its terminal window, under the ring's own Ctrl-C rule.
    #[cfg(feature = "interactive")]
    {
        crate::desktop::tick_pump();
        while let Some(b) = crate::desktop::term_getc() {
            type_byte(b);
        }
    }
    // SAFETY: as `watch_interrupt`.
    unsafe { (*core::ptr::addr_of_mut!(RING)).take_interrupt() }
}

/// One byte as if the device had offered it, and the next one kept: the boot suite's console.
pub fn type_byte(byte: u8) {
    // SAFETY: as `watch_interrupt`.
    unsafe { (*core::ptr::addr_of_mut!(RING)).push(byte) };
}

pub fn take_typed() -> Option<u8> {
    // SAFETY: as `watch_interrupt`.
    unsafe { (*core::ptr::addr_of_mut!(RING)).pop() }
}
