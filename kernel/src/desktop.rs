//! This target's LIVE desktop: the SHARED desktop (`kernel_core::desktop`, ADR-085) plus the
//! three things that belong to the platform — who owns the static, which interrupt wakes the
//! pump, and where the frames come from.
//!
//! The aarch64 posture: the desktop is installed by the boot (before the SMMUv3 gate, so its
//! backing frames are inside the stage-2 identity domain that enforcement covers), and pumped
//! from the EL1 IRQ handler on the generic timer PPI, which only an interactive boot arms. A
//! non-interactive gate therefore composes the FIRST frame and then stands still — the desktop
//! is up and proved, and nothing is claimed about motion nobody is there to see.
//!
//! Two contexts touch the desktop and they never overlap: the timer IRQ (which runs with IRQs
//! masked by the hardware until `eret`) and the console's main thread, which enters only through
//! [`with_desktop`] with `DAIF.I` set. No lock is taken, for the same reason x86-64 takes none.

use core::sync::atomic::{AtomicBool, Ordering};

use alloc::vec::Vec;
use kernel_core::desktop::Desktop as CoreDesktop;
use kernel_core::virtioblk::MmioTransport;

use crate::virtio::{Aarch64Virtio, Gpu, Input};

type Desktop = CoreDesktop<Aarch64Virtio, MmioTransport>;

static mut DESKTOP: Option<Desktop> = None;
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Bring the desktop up over this machine's own frames. Returns how many windows came up.
pub fn install(gpu: Gpu, kb: Input, tab: Input) -> Result<usize, &'static str> {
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
    // SAFETY: the GPU and both input devices were brought up by this boot and are exclusively
    // ours here; the pages are identity-mapped frames this kernel owns for the machine's life.
    let mut d = unsafe { Desktop::install(gpu, kb, tab, pages, geom)? };
    // SAFETY: single-threaded boot, interrupts off; nothing else holds the desktop yet.
    match unsafe { d.recovery_check(crate::frames::free_count(), crate::frames::total_count()) } {
        Ok(()) => crate::kprintln!("[desktop] RECOVERY: display lost and recovered, live desktop"),
        Err(why) => crate::kprintln!("[desktop] RECOVERY FAILED: {}", why),
    }
    kernel_core::edid::resident::set_running(geom.0, geom.1);
    let windows = d.window_count();
    // SAFETY: single-threaded boot with IRQs masked; this is the only writer the static has
    // until the timer IRQ starts pumping.
    unsafe {
        (*core::ptr::addr_of_mut!(DESKTOP)) = Some(d);
    }
    ENABLED.store(true, Ordering::Relaxed);
    Ok(windows)
}

/// The pump, on the generic timer PPI (interactive boots only — see the module docs).
#[cfg(feature = "interactive")]
pub fn tick_pump() {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    // SAFETY: IRQ context with IRQs masked until `eret`; the main thread only touches the static
    // with `DAIF.I` set, so no other reference exists while this one lives.
    let d = unsafe { (*core::ptr::addr_of_mut!(DESKTOP)).as_mut() };
    let Some(d) = d else { return };
    // SAFETY: the devices are live (DRIVER_OK at boot) and this is the sole live reference.
    unsafe { d.pump(crate::frames::free_count(), crate::frames::total_count()) };
}

/// Did this machine install a live desktop? Only the interrupt bring-up asks, and only an
/// interactive boot has one — a gate build installs the desktop, composes its first frame and
/// never arms a timer, which is exactly what ADR-085 names.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub fn is_live() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The main thread's ONLY door to the desktop: runs `f` with IRQs masked so the pump cannot run
/// underneath it. `None` when no desktop was installed.
#[cfg(feature = "interactive")]
fn with_desktop<R>(f: impl FnOnce(&mut Desktop) -> R) -> Option<R> {
    if !ENABLED.load(Ordering::Relaxed) {
        return None;
    }
    let was_unmasked = crate::conirq::mask_irqs_pub();
    // SAFETY: IRQs are masked, so the pump (the only other writer) cannot run; this is the sole
    // live reference for the closure's duration.
    let out = unsafe { (*core::ptr::addr_of_mut!(DESKTOP)).as_mut().map(f) };
    if was_unmasked {
        crate::conirq::unmask_irqs_pub();
    }
    out
}

/// One key event from the USB keyboard (ADR-290), routed as the virtio keyboard's are.
#[cfg(feature = "interactive")]
pub fn key_event(ev: kernel_core::vinput::RawEvent) {
    let _ = with_desktop(|d| d.key_event(ev));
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
}

/// Show program `owner`'s frame in its window (ADR-215). Main thread only.
#[cfg(feature = "interactive")]
pub fn present_app(
    owner: u64,
    spec: kernel_core::appwin::FrameSpec,
    fill: &mut dyn FnMut(&mut [u8]) -> bool,
) -> bool {
    with_desktop(|d| d.present_app(owner, spec, fill).is_ok()).unwrap_or(false)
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
    with_desktop(|d| d.set_persona(p))
}

#[cfg(feature = "interactive")]
pub fn close_app(owner: u64) {
    let _ = with_desktop(|d| d.close_app(owner));
}

/// The console's output reaches the terminal window (ADR-083). Main thread only.
#[cfg(feature = "interactive")]
pub fn term_write(bytes: &[u8]) {
    let _ = with_desktop(|d| d.term_write(bytes));
}

/// The terminal window's paste request (ADR-323).
#[cfg(feature = "interactive")]
pub fn take_paste(out: &mut [u8]) -> usize {
    with_desktop(|d| d.take_paste(out)).unwrap_or(0)
}

/// One keystroke the input session routed into the terminal window, if any.
#[cfg(feature = "interactive")]
pub fn term_getc() -> Option<u8> {
    with_desktop(|d| d.term_getc()).flatten()
}

/// The facts the console's `input` command reports.
#[cfg(feature = "interactive")]
pub fn facts() -> Option<kernel_core::shell::InputFacts> {
    with_desktop(|d| d.facts())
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

/// Switch the running desktop to `w` x `h` (ADR-196). The desktop is taken apart to its devices,
/// its backing returned to the frame pool, and installed again at the new mode through the same
/// path the boot uses; if the new mode cannot be installed, the old one is. Main thread only.
#[cfg(feature = "interactive")]
pub fn set_mode(w: u32, h: u32) -> Result<(u32, u32), &'static str> {
    use kernel_core::frameown::Owner;
    let facts = kernel_core::edid::resident::facts().ok_or("this machine has no display")?;
    let modes = facts.edid.as_ref().map(|e| e.modes()).unwrap_or(&[]);
    if !ENABLED.load(Ordering::Relaxed) {
        return Err("this machine has no desktop to switch");
    }
    if with_desktop(|d| d.display_down()) == Some(true) {
        return Err(kernel_core::desktop::DISPLAY_DOWN);
    }
    if crate::heap::free_bytes()
        < kernel_core::desktop::MODE_SWITCH_HEAP_FLOOR + kernel_core::desktop::MODE_SWITCH_HEAP_COST
    {
        return Err("the kernel heap (which never frees) cannot afford another switch; the mode chosen at boot stays until reboot");
    }
    // Validated BEFORE anything is torn down: a refused request costs nothing. The frames the
    // current desktop holds count as free, since the switch returns them first.
    let (cw, ch) = kernel_core::edid::resident::facts()
        .and_then(|f| f.running)
        .unwrap_or((kernel_core::desktop::W, kernel_core::desktop::H));
    let held = kernel_core::desktop::pages_for(cw, ch);
    kernel_core::desktop::mode_allowed((w, h), modes, crate::frames::free_count() + held)?;
    if (w, h) == (cw, ch) {
        return Ok((w, h));
    }
    let was_unmasked = crate::conirq::mask_irqs_pub();
    ENABLED.store(false, Ordering::Relaxed);
    // SAFETY: IRQs are masked and the pump is disabled; this is the only reference.
    let Some(old) = (unsafe { (*core::ptr::addr_of_mut!(DESKTOP)).take() }) else {
        if was_unmasked {
            crate::conirq::unmask_irqs_pub();
        }
        return Err("this machine has no desktop to switch");
    };
    let old_geom = old.framebuffer_size();
    // SAFETY: the devices are live and ours; the desktop is gone after this call.
    let (gpu, kb, tab, pages) = unsafe { old.into_devices() };
    for pa in &pages {
        let _ = crate::frames::free_addr_as(*pa, Owner::KERNEL);
    }
    let target = kernel_core::desktop::mode_allowed((w, h), modes, crate::frames::free_count());
    let geom = target.unwrap_or(old_geom);
    let result = reinstall(gpu, kb, tab, geom);
    if was_unmasked {
        crate::conirq::unmask_irqs_pub();
    }
    match (target, result) {
        (Ok(g), Ok(())) => Ok(g),
        (Err(why), Ok(())) => Err(why),
        (_, Err(why)) => Err(why),
    }
}

#[cfg(feature = "interactive")]
fn reinstall(gpu: Gpu, kb: Input, tab: Input, geom: (u32, u32)) -> Result<(), &'static str> {
    let need = kernel_core::desktop::pages_for(geom.0, geom.1);
    let mut pages: Vec<usize> = Vec::with_capacity(need);
    for _ in 0..need {
        match crate::frames::alloc_zeroed() {
            Some(f) => pages.push(f.addr()),
            None => return Err("the frame allocator could not cover the new mode"),
        }
    }
    pages.sort_unstable();
    // SAFETY: the devices were live and handed back by `into_devices`; the pages are ours.
    let d = unsafe { Desktop::install(gpu, kb, tab, pages, geom)? };
    kernel_core::edid::resident::set_running(geom.0, geom.1);
    // SAFETY: IRQs are masked by the caller and the pump is disabled.
    unsafe {
        (*core::ptr::addr_of_mut!(DESKTOP)) = Some(d);
    }
    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}
