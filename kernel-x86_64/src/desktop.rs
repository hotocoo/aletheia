//! This target's LIVE desktop: the SHARED desktop (`kernel_core::desktop`, ADR-085) plus the
//! three things that belong to the platform — who owns the static, which interrupt wakes the
//! pump, and where the frames come from.
//!
//! Everything the desktop DOES now lives in `kernel-core` beside the contracts it runs
//! (composition ADR-077/078, the input session ADR-079, real devices ADR-080, the terminal
//! ADR-083, the managed window set ADR-084). What stays here is what only this CPU can answer.
//!
//! # The concurrency posture, stated rather than implied
//!
//! This kernel is single-running-CPU (the SMP suite parks its APs). Two contexts touch the
//! desktop and they never overlap: the IRQ0 (PIT) handler, which calls [`request_pump`],
//! and the main thread, which enters through [`service_pending`] / [`with_desktop`],
//! inside `without_interrupts`. Neither can preempt the other, so every mutation is serialized
//! by the CPU's interrupt flag and no lock is needed — and none is taken, because the main
//! thread also holds console locks that an IRQ path must never spin on.

#[cfg(feature = "input-msix")]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicBool, Ordering};

use alloc::vec::Vec;
use kernel_core::desktop::Desktop as CoreDesktop;
use kernel_core::virtiopci::PciTransport;

use crate::virtio::{Gpu, InputDev, X86Virtio};

/// This target's desktop: the shared one, over this target's HAL and transport.
type Desktop = CoreDesktop<X86Virtio, PciTransport>;

static mut DESKTOP: Option<Desktop> = None;
/// Pump enable — set once by [`install`], never cleared. The foreground side uses this to decide
/// whether a desktop exists; IRQ0 deliberately does not read it because the timer path should
/// only perform its required accounting, acknowledgement, and wakeup store.
static ENABLED: AtomicBool = AtomicBool::new(false);
/// Set by IRQ0 and consumed by the foreground context. Keeping the desktop pump out of interrupt
/// context removes compositor, input-device, and framebuffer work from the hard IRQ latency path.
static PENDING: AtomicBool = AtomicBool::new(false);
#[cfg(feature = "input-msix")]
static LAST_INPUT_MSIX_SEQ: AtomicU64 = AtomicU64::new(0);
#[cfg(feature = "input-msix")]
static LAST_TIMER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Bring the desktop up and hand back the GPU function's FULL grant list (backing pages
/// included) for the VT-d window builder. Called BEFORE the vt-d gate: every page the desktop
/// will ever touch must be inside the granted window when enforcement turns on (ADR-073).
pub fn install(
    gpu: Gpu,
    kb: InputDev,
    tab: InputDev,
) -> Result<Vec<kernel_core::dma::Grant>, &'static str> {
    // The desktop runs at the display's best mode when this machine can back it (ADR-192).
    let best = kernel_core::edid::resident::facts()
        .and_then(|f| f.best)
        .map(|m| (m.width, m.height));
    let geom = kernel_core::desktop::choose_geometry(best, crate::frames::free_count());
    let need = kernel_core::desktop::pages_for(geom.0, geom.1);
    crate::kprintln!(
        "[desktop] {}x{} ({} backing pages; display best {:?})",
        geom.0,
        geom.1,
        need,
        best
    );
    let mut pages: Vec<usize> = Vec::with_capacity(need);
    for _ in 0..need {
        match crate::frames::alloc_zeroed() {
            Some(f) => pages.push(f.addr()),
            None => return Err("the frame allocator could not cover the desktop's backing store"),
        }
    }
    // Ascending order: the surface and the device read the pages in the SAME order, so sorting
    // changes nothing but how many runs the backing needs (ADR-192).
    pages.sort_unstable();
    crate::kprintln!(
        "[desktop] backing in {} contiguous run(s)",
        kernel_core::virtiogpu::backing_runs(&pages).len()
    );
    // SAFETY: the GPU and both input functions were brought up by the boot and are exclusively
    // ours here; the pages are identity-mapped frames this kernel owns for the machine's life.
    let mut d = unsafe { Desktop::install(gpu, kb.dev, tab.dev, pages, geom)? };
    // SAFETY: single-threaded boot, interrupts off; nothing else holds the desktop yet.
    match unsafe { d.recovery_check(crate::frames::free_count(), crate::frames::total_count()) } {
        Ok(()) => crate::kprintln!("[desktop] RECOVERY: display lost and recovered, live desktop"),
        Err(why) => crate::kprintln!("[desktop] RECOVERY FAILED: {}", why),
    }
    let grants = d.gpu_grants();
    // SAFETY: single-threaded boot with IF=0; this is the only writer the static ever has until
    // IRQ0 takes over, and IRQ0 cannot run mid-instruction.
    unsafe {
        (*core::ptr::addr_of_mut!(DESKTOP)) = Some(d);
    }
    ENABLED.store(true, Ordering::Relaxed);
    Ok(grants)
}

/// Request desktop service from IRQ0. See the module docs for the deferred-work posture.
pub fn request_pump() {
    // Deliberately unconditional: a pre-install timer tick is harmless and removing the extra
    // atomic load from IRQ0 shortens the hard-interrupt path. The foreground side discards the
    // pending bit while ENABLED is false.
    PENDING.store(true, Ordering::Release);
}

/// Foreground-side desktop service. One atomic exchange coalesces timer ticks while the shell is
/// busy and keeps compositor, input-device, and framebuffer work out of the hard IRQ path.
#[cfg(feature = "interactive")]
pub fn service_pending() {
    if !PENDING.swap(false, Ordering::Acquire) || !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        // SAFETY: interrupts are disabled for the entire mutable borrow, so IRQ0 cannot race the
        // singleton. The devices remain live for the machine's lifetime after install().
        let d = unsafe { (*core::ptr::addr_of_mut!(DESKTOP)).as_mut() };
        if let Some(d) = d {
            // Sample immediately before foreground queue/frame work starts when the MSI-X
            // qualification path is enabled. The normal interactive build keeps this diagnostic
            // instrumentation out of the hot path entirely.
            #[cfg(feature = "input-msix")]
            {
                crate::idt::sample_input_msix_wakeup(&LAST_INPUT_MSIX_SEQ);
                crate::idt::sample_timer_wakeup(&LAST_TIMER_SEQ);
            }
            unsafe { d.pump(crate::frames::free_count(), crate::frames::total_count()) };
        }
    });
}

/// Did this machine install a live desktop? One relaxed load; the console's interrupt bring-up
/// asks this to decide whether the PIT tick stays unmasked (the pump runs on it) or is quieted.
#[cfg(feature = "interactive")]
pub fn is_live() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The main thread's ONLY door to the desktop: runs `f` with interrupts disabled so the pump
/// cannot run underneath it. `None` when no desktop was installed.
fn with_desktop<R>(f: impl FnOnce(&mut Desktop) -> R) -> Option<R> {
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        // SAFETY: IF is clear, so the pump (the only other writer) cannot run; this is the sole
        // live reference for the closure's duration.
        let d = unsafe { (*core::ptr::addr_of_mut!(DESKTOP)).as_mut() }?;
        Some(f(d))
    })
}

/// The console's output reaches the terminal window (ADR-083). Main thread only; a machine with
/// no desktop drops the bytes on the floor exactly as it always did.
#[cfg(feature = "interactive")]
pub fn term_write(bytes: &[u8]) {
    let _ = with_desktop(|d| d.term_write(bytes));
}

/// The terminal window's paste request (ADR-323).
#[cfg(feature = "interactive")]
pub fn take_paste(out: &mut [u8]) -> usize {
    with_desktop(|d| d.take_paste(out)).unwrap_or(0)
}

/// One keystroke the input session routed into the focused terminal window, if any — the
/// console's `getc` asks after the serial/PS-2 ring (ADR-083). Main thread only.
#[cfg(feature = "interactive")]
pub fn term_getc() -> Option<u8> {
    with_desktop(|d| d.term_getc()).flatten()
}

/// The facts the console's `input` command reports. `None` = this machine never installed a
/// desktop, and the command says so rather than inventing zeros.
pub fn facts() -> Option<kernel_core::shell::InputFacts> {
    with_desktop(|d| d.facts())
}

/// Windows the manager holds open right now — the boot log names how many came up (ADR-084).
pub fn window_count() -> usize {
    with_desktop(|d| d.window_count()).unwrap_or(0)
}

/// Publish the console's namespace to the desktop's file panel (ADR-137).
///
/// The console owns the filesystem and the device; the desktop owns only the view. The listing
/// therefore crosses HERE, on the main thread between keystrokes, and never on the pump's tick.
#[cfg(feature = "interactive")]
pub fn set_file_listing<I: Iterator<Item = kernel_core::filepanel::FileRow>>(
    entries: I,
    free_blocks: u32,
    total_blocks: u32,
) {
    let _ = with_desktop(|d| d.set_file_listing(entries, free_blocks, total_blocks));
}

/// The name the operator last opened in the file panel, if any. Cheap enough to ask on every idle
/// turn of the console loop: it takes a latched value and allocates nothing.
#[cfg(feature = "interactive")]
pub fn take_file_activation() -> Option<[u8; kernel_core::filepanel::NAME_CAP]> {
    with_desktop(|d| d.take_file_activation()).flatten()
}

/// The URL the person entered in the desktop's browser window, if any (ADR-157). Cheap enough to
/// ask on every idle turn of the console loop: it takes a latched value and allocates nothing.
#[cfg(feature = "interactive")]
pub fn take_navigation() -> Option<kernel_core::desktop::BrowserRequest> {
    with_desktop(|d| d.take_navigation()).flatten()
}

/// Show a fetched page in the desktop's browser window (ADR-157).
#[cfg(feature = "interactive")]
pub fn set_browser_page(text: &[u8]) {
    let _ = with_desktop(|d| d.set_browser_page(text));
}

/// One key event from the USB keyboard (ADR-290), routed as the virtio keyboard's are.
#[cfg(feature = "interactive")]
pub fn key_event(ev: kernel_core::vinput::RawEvent) {
    let _ = with_desktop(|d| d.key_event(ev));
    request_pump();
}

/// The USB mouse's queued events (ADR-306), routed as the tablet's are. All under one borrow, so
/// the tablet's cannot land inside a batch.
#[cfg(feature = "interactive")]
pub fn pointer_events(mut next: impl FnMut() -> Option<kernel_core::vinput::RawEvent>) {
    let Some(first) = next() else {
        return;
    };
    let _ = with_desktop(|d| {
        d.pointer_event(first);
        while let Some(ev) = next() {
            d.pointer_event(ev);
        }
    });
    request_pump();
}

/// Show program `owner`'s frame in its window (ADR-215). Main thread only; the pump is asked to
/// run so the frame reaches the screen.
#[cfg(feature = "interactive")]
pub fn present_app(
    owner: u64,
    spec: kernel_core::appwin::FrameSpec,
    fill: &mut dyn FnMut(&mut [u8]) -> bool,
) -> bool {
    let ok = with_desktop(|d| d.present_app(owner, spec, fill).is_ok()).unwrap_or(false);
    if ok {
        request_pump();
    }
    ok
}

/// The next input event for program `owner`'s window (ADR-216), as `SYS_POLL_INPUT` returns it.
#[cfg(feature = "interactive")]
pub fn poll_app(owner: u64) -> u64 {
    with_desktop(|d| d.poll_app(owner).unwrap_or(u64::MAX)).unwrap_or(u64::MAX)
}

/// Program `owner` ended: its window closes (ADR-215). Main thread only.
/// The desktop's look now (ADR-220). Main thread only.
#[cfg(feature = "interactive")]
pub fn persona() -> Option<kernel_core::persona::ShellPersona> {
    with_desktop(|d| d.persona())
}

/// Give the desktop look `p` (ADR-220); the look now in force. Main thread only.
#[cfg(feature = "interactive")]
pub fn set_persona(
    p: kernel_core::persona::ShellPersona,
) -> Option<kernel_core::persona::ShellPersona> {
    let now = with_desktop(|d| d.set_persona(p));
    request_pump();
    now
}

#[cfg(feature = "interactive")]
pub fn close_app(owner: u64) {
    let _ = with_desktop(|d| d.close_app(owner));
    request_pump();
}
