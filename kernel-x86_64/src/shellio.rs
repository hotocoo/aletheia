//! The x86-64 seam for the interactive console (REQ-CON-001, ADR-044).
//!
//! `kernel_core::shell` owns the editor, the commands, the refusals and the loop. What is genuinely
//! this target's: where a typed byte comes from (COM1's receive buffer, port I/O so it works after
//! `ExitBootServices`), the machine's facts, and how to stop (`isa-debug-exit`, then `cli; hlt`).
use kernel_core::device::DeviceGuard;
use kernel_core::fs;
#[cfg(feature = "interactive")]
use kernel_core::fs::Filesystem;
use kernel_core::shell::{self, ShellHost};
use kernel_core::spine::{CapEngine, CapToken, Constraints, Scope};
#[cfg(feature = "interactive")]
use kernel_core::storage::BlockDevice;
use kernel_core::storage::MemBlockDevice;
use kernel_core::Hal;

use crate::frames;
use crate::hal::ActiveHal;

/// This target's answers to the questions a command may ask.
pub struct Host {
    authority: CapEngine,
    offered: [CapToken; 2],
}

impl Host {
    /// Construct initial console subject with explicit, attenuable authority. This is still a root
    /// console by policy, but command effects now require real capability evaluation rather than a
    /// boolean ambient-privilege hook.
    fn privileged() -> Self {
        let mut authority = CapEngine::new(0xA11E_7B03, 0);
        let console = authority.mint(
            "human:console",
            "console.*",
            Scope::All,
            Constraints::none(),
        );
        let system = authority.mint("human:console", "system.*", Scope::All, Constraints::none());
        Host {
            authority,
            offered: [console, system],
        }
    }
}

impl ShellHost for Host {
    #[cfg(feature = "interactive")]
    fn usb_disk(
        &self,
        block: Option<u64>,
        out: &mut [u8],
    ) -> Result<kernel_core::xhci::StickFacts, &'static str> {
        crate::usbkbd::disk(block, out)
    }
    fn net_lease(&self, force: bool) -> Option<kernel_core::virtionet::LeaseEvent> {
        crate::netstatic::keep_lease(force)
    }
    fn net_facts(&self) -> Option<shell::NetFacts> {
        crate::netstatic::facts()
    }
    fn capabilities(&self, f: &mut dyn FnMut(&str, &str, bool)) {
        self.authority.for_each_offered(&self.offered, f);
    }
    fn wall_clock(
        &self,
    ) -> Result<kernel_core::clock::UnixSeconds, kernel_core::clock::ClockRefusal> {
        use kernel_core::clock::WallClock;
        crate::rtc::CmosRtc::new().read_utc()
    }
    fn arch(&self) -> &str {
        ActiveHal::arch_name()
    }
    fn uptime_ns(&self) -> u64 {
        ActiveHal::ticks_to_ns(ActiveHal::timer_ticks())
    }
    fn free_frames(&self) -> usize {
        frames::free_count()
    }
    fn total_frames(&self) -> usize {
        frames::total_count()
    }
    fn privilege(&self) -> u64 {
        ActiveHal::current_privilege()
    }
    fn supervisor_terminated(&self) -> usize {
        crate::usermode::supervisor().terminated()
    }
    fn supervisor_escalations(&self) -> usize {
        crate::usermode::supervisor().escalations()
    }
    fn program_target(&self) -> Option<kernel_core::elf::Target> {
        Some(crate::usermode::PROGRAM_TARGET)
    }
    fn run_programs(
        &self,
        set: &[(&kernel_core::elf::Placement, &[u8])],
        services: &mut dyn kernel_core::progout::ProgramServices,
    ) -> Option<alloc::vec::Vec<shell::ProgramRun>> {
        crate::usermode::run_programs_live(set, services)
    }
    fn start_program(
        &self,
        name: &str,
        program: &kernel_core::elf::Placement,
        args: &[u8],
    ) -> Result<u32, &'static str> {
        crate::usermode::start_program_live(name, program, args)
    }
    fn hand_job_writes(&self, id: u32, writes: kernel_core::progout::JobWrites) {
        crate::usermode::hand_job_writes_live(id, writes)
    }

    fn jobs_live(&self) -> bool {
        crate::usermode::jobs_live()
    }
    /// Only the PIT kept running for the desktop or a USB keyboard ends the halt (ADR-287), so a
    /// wake is late by one tick at most. A console-only machine stops the PIT (ADR-168), so there
    /// the console keeps asking for turns.
    fn jobs_resting(&self) -> bool {
        #[cfg(feature = "interactive")]
        return crate::usermode::jobs_asleep()
            && (crate::desktop::is_live() || crate::usbkbd::is_armed());
        #[cfg(not(feature = "interactive"))]
        false
    }
    fn tick_jobs(
        &self,
        services: &mut dyn kernel_core::progout::ProgramServices,
        ended: &mut dyn FnMut(u32, &kernel_core::jobs::JobName, &shell::ProgramRun),
    ) {
        crate::usermode::tick_jobs_live(services, ended)
    }
    fn jobs(&self, each: &mut dyn FnMut(&kernel_core::jobs::JobFacts)) {
        crate::usermode::list_jobs(each)
    }
    fn kill_job(&self, id: u32) -> Option<(kernel_core::jobs::JobName, shell::ProgramRun)> {
        crate::usermode::kill_job_live(id)
    }
    fn random(&self, out: &mut [u8]) -> Result<(), &'static str> {
        crate::netstatic::random(out)
    }
    fn set_job_weight(&self, id: u32, weight: u32) -> Result<u32, Option<u32>> {
        crate::usermode::set_job_weight_live(id, weight)
    }
    fn run_tasks(&self) -> Option<shell::TaskRun> {
        Some(crate::usermode::run_tasks_live())
    }
    fn authorize(&self, action: shell::ShellAction) -> bool {
        shell::authorize_with_capabilities(&self.authority, &self.offered, action)
    }
    #[cfg(feature = "interactive")]
    fn input_dropped(&self) -> u64 {
        crate::conirq::dropped()
    }
    /// ADR-196: switching the desktop's mode at runtime is not offered on this target yet.
    fn set_display_mode(&self, w: u32, h: u32) -> Result<(u32, u32), &'static str> {
        let _ = (w, h);
        Err("x86-64: the GPU sits behind a VT-d window fixed at boot; the mode is chosen at boot only")
    }
    #[cfg(feature = "interactive")]
    fn persona(&self) -> Option<kernel_core::persona::ShellPersona> {
        crate::desktop::persona()
    }
    #[cfg(feature = "interactive")]
    fn set_persona(
        &self,
        p: kernel_core::persona::ShellPersona,
    ) -> Result<kernel_core::persona::ShellPersona, &'static str> {
        crate::desktop::set_persona(p).ok_or("this machine has no live desktop to restyle")
    }
    #[cfg(feature = "interactive")]
    fn set_refresh(&self, hz: u32) -> Result<u32, &'static str> {
        if !crate::desktop::is_live() {
            return Err("this machine has no live desktop to refresh");
        }
        // The PIT is the desktop's tick here (ADR-080): it runs at the new rate from now on.
        let hz = kernel_core::settings::set_pump_hz(hz);
        crate::pit::set_rate(hz);
        Ok(hz)
    }
    /// The live desktop's session facts (ALET-P2-021's hardware rung, ADR-080), read from
    /// the pump's atomic ledger — one machine word per fact, so a concurrent PIT pump cannot
    /// tear a readout. `None` = no desktop was installed, and the command says so.
    fn input_facts(&self) -> Option<shell::InputFacts> {
        crate::desktop::facts()
    }
    #[cfg(feature = "interactive")]
    fn blk_irq_stats(&self) -> Option<(u64, u64, u64)> {
        BLK_WAITING
            .load(core::sync::atomic::Ordering::Relaxed)
            .then(|| {
                (
                    crate::idt::blk_msix_hits(),
                    BLK_SLEEPS.load(core::sync::atomic::Ordering::Relaxed),
                    BLK_TIMER_ENDED.load(core::sync::atomic::Ordering::Relaxed),
                )
            })
    }
    fn input_irq_stats(&self) -> Option<((u64, u64, u64, u64), (u64, u64, u64))> {
        #[cfg(feature = "input-msix")]
        {
            Some((
                crate::idt::input_msix_stats(),
                crate::idt::timer_wakeup_stats(),
            ))
        }
        #[cfg(not(feature = "input-msix"))]
        {
            None
        }
    }
    /// `sti; hlt` — safe here because this target's console is interrupt-driven through the 8259A on
    /// IRQ4 (REQ-CON-002), and the UART interrupt is what ends the wait.
    ///
    /// `sti` before `hlt` rather than a bare `hlt`, and the ordering is the whole correctness
    /// argument: `hlt` with interrupts masked is a machine that never wakes. `sti` has a
    /// one-instruction interrupt shadow, so the pair cannot lose an interrupt that arrives between
    /// them — this is the canonical idle idiom for exactly that reason.
    fn heap_bytes(&self) -> Option<(usize, usize)> {
        Some((crate::heap::live_bytes(), crate::heap::free_bytes()))
    }
    fn idle(&self) {
        // Check-then-sleep with interrupts masked, so input that arrived after the loop's last
        // `pop` is never slept on (ADR-180). Without the interactive console there is no ring and
        // no loop that idles, so the trait's do-nothing default is the honest answer.
        #[cfg(feature = "interactive")]
        crate::conirq::wait_for_input();
    }
    fn cpu_count(&self) -> usize {
        crate::smp::declared_cpu_count()
    }
    /// Reset through the i8042's pulse line — the reset path that exists on every PC-compatible
    /// machine, including the one this OS is qualified on under two hypervisors. It is asserted
    /// rather than requested: the controller drives the CPU's RESET pin, so nothing after the write
    /// runs on a machine that has one. A machine that does NOT (a legacy-free platform, the same
    /// case the keyboard driver already handles) falls through, and the spin below is what makes
    /// that visible as "the machine did not restart" rather than as a jump into whatever the halt
    /// path happened to leave behind.
    fn reboot(&self) -> bool {
        // SAFETY: a single byte to the i8042 command port. Interrupts are cleared first so nothing
        // runs between the request and the reset the hardware performs.
        unsafe {
            x86_64::instructions::interrupts::disable();
            x86_64::instructions::port::Port::<u8>::new(0x64).write(0xFEu8);
        }
        for _ in 0..100_000_000u64 {
            core::hint::spin_loop();
        }
        false
    }

    fn program_net(&self) -> Option<&'static mut dyn kernel_core::progsock::Port> {
        crate::netstatic::program_net()
    }

    /// A real TCP conversation with a peer, over the device the boot suite proved (ADR-140). A
    /// machine with no network keeps the trait's default refusal instead of reporting an empty
    /// answer that would read as a silent peer.
    fn tcp_fetch(
        &self,
        ip: [u8; 4],
        port: u16,
        request: &[u8],
        reply: &mut [u8],
    ) -> Result<usize, &'static str> {
        crate::netstatic::fetch(ip, port, request, reply)
    }

    /// One peer served on a port, over the same device (ADR-276).
    fn tcp_serve(
        &self,
        port: u16,
        peers: u32,
        reply: &[u8],
        request: &mut [u8],
        each: &mut dyn FnMut(&kernel_core::tcpnet::Served, &[u8]),
    ) -> Result<(), &'static str> {
        crate::netstatic::serve(port, peers, reply, request, each)
    }

    fn dns_resolve(
        &self,
        server: [u8; 4],
        port: u16,
        name: &[u8],
    ) -> Result<kernel_core::dns::Resolved, &'static str> {
        crate::netstatic::resolve(server, port, name)
    }

    /// A protected conversation with a peer, over the same device, judged at this machine's own
    /// clock, trusting exactly the root the operator named (ADR-151).
    fn tls_fetch(
        &self,
        ip: [u8; 4],
        port: u16,
        server_name: &[u8],
        pin: [u8; 32],
        request: &[u8],
        reply: &mut [u8],
    ) -> Result<kernel_core::tlsclient::TlsReport, &'static str> {
        crate::netstatic::fetch_tls(ip, port, server_name, pin, request, reply)
    }
}

/// Blocks for the console's scratch namespace when no disk is attached.
const SCRATCH_BLOCKS: usize = fs::FILE_DATA_START + 64;

/// The console under a merciless storm (ADR-089): the dispatcher at command volume, measured on
/// THIS machine's own heap. Failure returns `(index, name)` → the caller exits `820 + index`.
pub fn storm() -> Result<u32, (u32, &'static str)> {
    let host = Host::privileged();
    kernel_core::shellstorm::storm_suite(
        &host,
        &mut || crate::heap::used_bytes(),
        |n, passed, name| {
            if passed {
                kprintln!("  [pass {:>2}] {}", n, name);
            } else {
                kprintln!("  [FAIL {:>2}] {}", n, name);
            }
        },
    )
}

/// Prove the console on this target, in kernel space, over a real namespace. Failure returns
/// `(index, name)` → the caller exits `250 + index`.
pub fn selftest() -> Result<u32, (u32, &'static str)> {
    let mut disk = MemBlockDevice::new(SCRATCH_BLOCKS);
    let host = Host::privileged();
    let mut guard = DeviceGuard::new_with_actions(
        &mut disk,
        "console.inspect",
        "console.write",
        "console.flush",
    );
    let mut device = guard.authorized_device(&host.authority, &host.offered);
    shell::console_suite(&host, &mut device, &mut |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    })
}

/// Console output goes through `kprint!`, not straight at the serial port: on this target the
/// framebuffer is a second sink, so a session is visible in a VM window and not only on the wire.
#[cfg(feature = "interactive")]
fn emit(s: &str) {
    kprint!("{}", s);
    // The console's SECOND surface (ADR-083): the same bytes land in the live desktop's terminal
    // window, painted by the compositor. No desktop, no-op.
    crate::desktop::term_write(s.as_bytes());
}

/// The console's input: the serial/PS-2 ring first, then a kept USB keyboard (ADR-255), then the
/// terminal window's queue - the virtio keyboard's keystrokes that the input session routed to the
/// focused window (ADR-083).
#[cfg(feature = "interactive")]
fn getc() -> Option<u8> {
    // Service timer-deferred desktop work before consuming input. The PIT IRQ is intentionally
    // only a wakeup, keeping hard-IRQ latency bounded while the GUI gets a 1 ms service cadence.
    crate::desktop::service_pending();
    crate::conirq::pop()
        .or_else(crate::usbkbd::getc)
        .or_else(crate::desktop::term_getc)
}

/// Mount the console's namespace, formatting only a device that carries none. A device that mounts
/// is NEVER reformatted — an interactive session must not be the thing that eats the disk.
#[cfg(feature = "interactive")]
fn mount_or_format<D: BlockDevice>(dev: &mut D) -> Option<Filesystem> {
    let mut fs = match Filesystem::mount(dev) {
        Ok(fs) => fs,
        Err(kernel_core::fs::FsError::NotFormatted) => {
            kprintln!("[console] no namespace on this device — formatting a fresh one");
            Filesystem::format(dev).ok()?;
            kernel_core::persist::note_formatted();
            Filesystem::mount(dev).ok()?
        }
        // Damaged, or the device would not read: formatting would open a machine that has
        // accounts to anyone (ADR-312).
        Err(e) => {
            kprintln!(
                "[console] the namespace cannot be mounted ({:?}); not formatting it",
                e
            );
            return None;
        }
    };
    // A namespace this boot created starts with `hello` (ADR-201); an older one is left alone.
    if kernel_core::persist::formatted_this_boot() {
        match shell::seed_namespace(
            &mut fs,
            dev,
            crate::usermode::PROGRAM_TARGET,
            &[
                ("hello", crate::usermode::USERLAND_HELLO),
                ("show", crate::usermode::USERLAND_SHOW),
                ("sort", crate::usermode::USERLAND_SORT),
                ("edit", crate::usermode::USERLAND_EDIT),
                ("tally", crate::usermode::USERLAND_TALLY),
                ("dial", crate::usermode::USERLAND_DIAL),
                ("echod", crate::usermode::USERLAND_ECHOD),
                ("query", crate::usermode::USERLAND_QUERY),
                ("counter", crate::usermode::USERLAND_COUNTER),
                ("draw", crate::usermode::USERLAND_DRAW),
                ("snake", crate::usermode::USERLAND_SNAKE),
            ],
        ) {
            Ok(()) => {
                kprintln!("[console] new namespace: seeded the programs `hello`, `show`, `sort`, `tally`, `dial`, `echod`, `counter`, `draw`, `snake`, `edit`, `trap` and `spin`")
            }
            Err(e) => kprintln!("[console] could not seed the namespace's programs: {:?}", e),
        }
    }
    Some(fs)
}

/// The desktop's file panel, served from the console's namespace (ADR-137). The console is the
/// only part of a live machine holding both a mounted filesystem and a device to read it with, so
/// the panel is refreshed from here — between keystrokes, where blocking costs a human nothing.
#[cfg(feature = "interactive")]
fn serve_file_panel<D: BlockDevice>(
    phase: shell::ServicePhase,
    fs: &Filesystem,
    dev: &mut D,
    out: &mut dyn FnMut(&str),
) -> bool {
    kernel_core::filepanel::service_panel(
        phase,
        fs,
        dev,
        out,
        &mut |rows, free, total| {
            crate::desktop::set_file_listing(rows.iter().copied(), free, total)
        },
        &mut crate::desktop::take_file_activation,
    )
}

#[cfg(feature = "interactive")]
fn session_on<D: BlockDevice>(dev: &mut D) -> ! {
    let host = Host::privileged();
    // Repeat reads of the namespace come from memory (ADR-232); the cache sits under the guard, so
    // every request is still authorized, and writes go through to the device.
    let mut cached = kernel_core::bcache::BlockCache::new(dev, kernel_core::bcache::CONSOLE_BLOCKS);
    let mut guard = DeviceGuard::new_with_actions(
        &mut cached,
        "console.inspect",
        "console.write",
        "console.flush",
    );
    let mut device = guard.authorized_device(&host.authority, &host.offered);
    let Some(mut fs) = mount_or_format(&mut device) else {
        kprintln!("[console] FATAL: no usable namespace");
        ActiveHal::exit(251)
    };
    // Interrupt-driven from here (REQ-CON-002, ADR-045): COM1 raises IRQ4, the handler moves the
    // bytes into the ring, and the loop reads the ring instead of polling a mostly-empty register.
    crate::conirq::init();
    shell::run_loop_serviced(
        &host,
        &mut fs,
        &mut device,
        &mut getc,
        &mut emit,
        &mut serve_file_panel,
        &mut shell::BrowserHooks {
            take_navigation: &mut crate::desktop::take_navigation,
            take_paste: &mut crate::desktop::take_paste,
            show_page: &mut crate::desktop::set_browser_page,
        },
    );
    ActiveHal::exit(0)
}

#[cfg(feature = "interactive")]
/// Whether the console's block device waits on its completion interrupt (ADR-260).
static BLK_WAITING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
#[cfg(feature = "interactive")]
/// Times a block wait slept in `hlt` for that interrupt.
static BLK_SLEEPS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "interactive")]
/// Sleeps the one-shot ended while the device had not interrupted: the dead-interrupt signature.
/// Counted here, not in the timer's handler, so a one-shot that expires in the instant after a
/// completion interrupt already woke the CPU (before the disarm) is not mistaken for one.
static BLK_TIMER_ENDED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
#[cfg(feature = "interactive")]
/// LAPIC one-shot ticks (bus clock / 16) bounding one sleep: about 134 ms under QEMU's 1 GHz bus.
/// The bound only matters when the interrupt is dead; 17 ms (ADR-260's first value) was shorter
/// than a loaded CI runner's slowest emulated read and counted live completions as bound wakes.
const BLK_WAKE_TICKS: u32 = 1 << 23;

#[cfg(feature = "interactive")]
/// The block device's completion wait (ADR-260): with interrupts on, sleep in `hlt` until the
/// completion interrupt (or the LAPIC one-shot that bounds the sleep) arrives, checking `ready`
/// with IF clear first so a completion that already landed is never slept on (the ADR-180 rule).
/// With interrupts off - the boot path, the mount before `conirq::init` - it spins, as before.
fn blk_wait(ready: &dyn Fn() -> bool) {
    use x86_64::instructions::interrupts;
    if !interrupts::are_enabled() {
        core::hint::spin_loop();
        return;
    }
    interrupts::disable();
    if ready() {
        interrupts::enable();
        return;
    }
    let (hits, fired) = (crate::idt::blk_msix_hits(), crate::idt::blk_bound_wakes());
    crate::smp::lapic_oneshot(crate::idt::BLK_TIMEOUT_VECTOR, BLK_WAKE_TICKS);
    BLK_SLEEPS.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    // SAFETY: the canonical idle pair; `sti`'s shadow covers the `hlt`.
    unsafe { core::arch::asm!("sti; hlt", options(nomem, nostack, preserves_flags)) };
    interrupts::disable();
    crate::smp::lapic_oneshot(crate::idt::BLK_TIMEOUT_VECTOR, 0);
    interrupts::enable();
    if kernel_core::devirq::slept_past_completion(
        crate::idt::blk_bound_wakes() != fired,
        ready,
        hits,
        crate::idt::blk_msix_hits,
    ) {
        BLK_TIMER_ENDED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(feature = "interactive")]
/// Route the persistent device's request queue to its own MSI-X vector and wait on it (ADR-260).
/// Any refusal leaves the device polled, and says so.
fn arm_blk_interrupt(disk: &mut crate::virtio::VirtioBlk) {
    // SAFETY: config-port reads only; the persistent device is the second virtio-blk function.
    let Some(bdf) = (unsafe { crate::pci::find_virtio_blk_nth(1) }) else {
        return;
    };
    // SAFETY: the function is ours and idle (no request in flight).
    let msix = crate::smp::enable_msi_target()
        .then(|| unsafe { crate::pci::enable_msix(bdf, crate::idt::BLK_MSIX_VECTOR) })
        .and_then(|r| r.ok());
    if msix.is_some() && disk.bind_queue_interrupt(0) {
        disk.set_completion_wait(Some(blk_wait));
        BLK_WAITING.store(true, core::sync::atomic::Ordering::Relaxed);
        kprintln!(
            "[console] block completions: MSI-X vector {:#x}, the CPU sleeps until the device answers",
            crate::idt::BLK_MSIX_VECTOR
        );
    } else {
        kprintln!("[console] block completions: polled (no MSI-X binding)");
    }
}

/// Enter the interactive console and never come back. The PERSISTENT disk is preferred when one is
/// attached, so what a user writes survives the reboot; a RAM disk otherwise.
#[cfg(feature = "interactive")]
pub fn interactive(disk_opt: Option<crate::virtio::VirtioBlk>) -> ! {
    kprintln!("");
    kprintln!("========================================");
    kprintln!(" Aletheia interactive console — type `help`");
    // The heap this console starts with, so a boot log shows the margin the desktop and every
    // suite left behind. The aarch64 interactive boot once reached this line with too little left
    // for the console's own RAM disk (ADR-154); a number here is how that is seen before it fails.
    kprintln!(
        "[console] heap: {} B used, {} B free",
        crate::heap::used_bytes(),
        crate::heap::free_bytes()
    );
    kprintln!("========================================");
    // The persistent device arrives ALREADY BROUGHT UP by the boot (before the VT-d gate turned
    // enforcement on) - constructing a new instance here would publish queues under an active
    // remapping unit, which the emulator mishandles (ADR-073).
    match disk_opt {
        Some(mut disk) => {
            // A request left with the device resets it instead of ending the disk (ADR-319).
            disk.enable_recovery();
            // The VT-d gate shortened this disk's wait to make its probes quick; a console write gets
            // the whole budget back, or a slow host would look like a wedge.
            disk.set_completion_budget_ns(kernel_core::virtioblk::SUBMIT_BUDGET_NS);
            #[cfg(feature = "interactive")]
            arm_blk_interrupt(&mut disk);
            kprintln!(
                "[console] namespace: the persistent virtio-blk device (writes survive reboot)"
            );
            session_on(&mut disk)
        }
        None => {
            kprintln!("[console] namespace: a RAM disk (no persistent device attached)");
            let mut disk = MemBlockDevice::new(SCRATCH_BLOCKS);
            session_on(&mut disk)
        }
    }
}

/// Prove the console's INPUT RING on this target (REQ-CON-002, ADR-045). The ring is what an
/// interrupt hands the shell; its overflow policy decides whether a burst truncates a line or
/// silently rewrites one, so it is proved on every target, not only the ones taking interrupts yet.
pub fn ring_selftest() -> Result<u32, (u32, &'static str)> {
    kernel_core::conring::ring_suite(&mut |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    })
}
