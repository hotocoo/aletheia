//! Aletheia microkernel reference (bare-metal aarch64, QEMU virt).
//!
//! Boot -> in-kernel capability-secure spine -> invariant selftests -> IPC benchmark -> exit.
//! Runs entirely in kernel space (EL1) and enforces the same invariants the M1 hosted System
//! Core proved in userspace (ADR-010: contract-honest rehosting on real privilege). The VM's
//! semihosting exit code is the machine-checkable verdict:
//!   0     => all invariants held (e2e PASS)
//!   10+i  => invariant i failed
//!   150+i => risk-advisor invariant i failed (REQ-ML-001, ADR-056) — this window overlaps the
//!            160+ family, so a risk-advisor failure is identified by its `[mlrisk] FAILED at
//!            risk-advisor invariant N: <name>` line, never by the exit code alone
//!   101   => kernel panic
//!   102   => unexpected CPU exception
#![no_std]
#![no_main]

extern crate alloc;

use core::arch::global_asm;
use core::panic::PanicInfo;

global_asm!(include_str!("boot.s"));
global_asm!(include_str!("vectors.s"));

#[macro_use]
mod uart;
mod arch;
mod bench;
mod conirq;
mod desktop;
mod devirq;
mod dtb;
mod frames;
mod fwcfg;
mod hal;
mod heap;
mod netstatic;
mod pci;
mod rtc;
mod semihosting;
mod shellio;
mod smmu;
mod smp;
#[cfg(feature = "interactive")]
mod usbkbd;
mod usermode;
mod virtio;
mod vm;

// The capability-secure spine + the M1 invariant suite are arch-independent and live in
// `kernel-core` — defined once, shared by all three targets (gap-register Issue 1). This kernel
// provides only its own backend (`hal`) + console (`kprintln!`).
use kernel_core::{selftest, spine};

/// Kernel entry, called from `_start` (boot.s) after stack + BSS setup.
#[no_mangle]
pub extern "C" fn kmain() -> ! {
    use hal::{ActiveHal, Hal};

    // What an INTERACTIVE boot pays for (ADR-163): every contract, none of the storms. The storms,
    // the soak, the bench and the performance pass prove bounds under load and are the bulk of
    // the boot's cost (docs/BOOT-COST.md); the gate image - built without the feature - proves
    // them on every push, so a person waiting for a prompt does not pay for them twice.
    const STORMS_AT_BOOT: bool = !cfg!(feature = "interactive");
    // Device-tree discovery runs BEFORE any frame churns: the DTB lives in RAM the frame
    // pool manages, so a late parse could read buffers long since handed out (ADR-074).
    smmu::discover_early();

    kprintln!("========================================");
    kprintln!(
        " Aletheia microkernel — HAL backend: {}",
        ActiveHal::arch_name()
    );
    kprintln!("========================================");
    kprintln!(
        "[hal] first-class targets: AMD64/x86-64, RISC-V  (aarch64 = bootstrap/dev; ADR-019)"
    );
    kprintln!("[boot] OK: stack ready, BSS clear");
    kprintln!("[boot] privilege level: {}", ActiveHal::current_privilege());
    kprintln!("[boot] timer freq: {} Hz", ActiveHal::timer_freq_hz());
    kprintln!("[boot] heap: {} B used after init", heap::used_bytes());
    kernel_core::boottime::start::<ActiveHal>();

    // Physical memory: bring up the frame allocator over the RAM above the static kernel region,
    // with its ownership table attached (REQ-MM-002). A pool whose tail has no ownership state
    // could not detect a double free there, so failing to attach is fatal, not a warning.
    if !frames::init() {
        kprintln!("[mm] FATAL: frame ownership table does not cover the pool");
        semihosting::exit(39);
    }
    kprintln!(
        "[mm] frame allocator: {} frames ({} MiB) free above kernel, up to {:#x}",
        frames::free_count(),
        frames::free_count() * frames::FRAME_SIZE / (1024 * 1024),
        frames::RAM_END,
    );

    kprintln!("");
    kprintln!("--- invariant selftests (M1 acceptance, re-proved in kernel space) ---");
    match selftest::run(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[selftest] ALL {} INVARIANTS HOLD", n);
            kprintln!(
                "[boot] selftest suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("selftest")
            );
        }
        Err((idx, name)) => {
            kprintln!("[selftest] FAILED at invariant {}: {}", idx, name);
            semihosting::exit(10 + idx as i32);
        }
    }

    // What a scancode MEANS (REQ-CON-003, ADR-049). This target has no PS/2 controller — the QEMU
    // `virt` machine exposes none, an honest architectural difference — but the decoder is
    // arch-independent and its output alphabet is the console's shared contract, so it is proved
    // here too rather than only where the hardware happens to be.
    kprintln!("");
    kprintln!("--- keyboard-decode selftests (scancodes to the bytes the console accepts) ---");
    match kernel_core::keymap::keymap_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[keys] ALL {} KEYBOARD-DECODE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] keys suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("keys")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[keys] FAILED at keyboard-decode invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(90 + idx as i32);
        }
    }

    // Capability lifetime across a reboot (REQ-CAP-008, ADR-048). The spine suite above proves
    // authority is correct while the machine is up; this proves what survives a restart and — far
    // more important — what a restored registry must REFUSE, since a persisted registry is
    // untrusted input and a load that trusts it is a minting path with no delegation behind it.
    kprintln!("");
    kprintln!("--- capability-lifetime selftests (a persisted registry is untrusted input) ---");
    match kernel_core::capstore::capstore_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[cap] ALL {} CAPABILITY-LIFETIME INVARIANTS HOLD", n);
            kprintln!(
                "[boot] cap suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("cap")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[cap] FAILED at capability-lifetime invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(110 + idx as i32);
        }
    }

    // The frozen risk forest this image carries (REQ-ML-001, ADR-056). It is ADVISORY: it may

    // The IOMMU contract (ALET-P1-018, ADR-071): per-device translation spaces,
    // deny-by-default, the kernel image unmappable on both sides, named faults.
    // Modeled in software (the boot heap cannot afford sweep churn - ADR-063);
    // hardware realization is scoped in the gap register.
    kprintln!("");
    kprintln!("--- iommu selftests (device-visible memory enforced by translation) ---");
    match kernel_core::iommu::iommu_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[iommu] ALL {} IOMMU-CONTRACT INVARIANTS HOLD", n);
            kprintln!(
                "[boot] iommu suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("iommu")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[iommu] FAILED at iommu-contract invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(130 + idx as i32);
        }
    }

    // The power/performance contract (ALET-P2-022, ADR-076): frequency is authority, heat is a
    // hard ceiling. Elevation into the overclock band needs a live per-domain grant (attenuated
    // on delegation, clamping the domain back to nominal on revocation), the thermal envelope is
    // absolute, a trip clamps every domain and latches a cooldown, the governor never overclocks
    // and parks zero-demand domains, device power moves only along legal arcs, and every act
    // lands in the audit ledger. Modeled in software (the boot heap cannot afford sweep churn -
    // ADR-063); a hardware rung (MSR/CPPC programming) stays scoped in the gap register.
    kprintln!("");
    kprintln!("--- power/performance selftests (frequency is authority, heat is a ceiling) ---");
    match kernel_core::pm::pm_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[pm] ALL {} POWER-PERFORMANCE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] pm suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("pm")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[pm] FAILED at power-performance invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(560 + idx as i32);
        }
    }
    // The composition contract (ALET-P2-021, ADR-077): pixels are authority, the scanout is
    // a hard bound. Surfaces answer only to their owner token, placements clip exactly to
    // the scanout, the painter's order is the z-order, buffers are size-honest, placement
    // changes are visible the same frame, and an unchanged frame writes ZERO pixels - the
    // cost of every frame is counted, not assumed. Modeled in software; composing onto REAL
    // scanout pixels over the virtio-gpu flush path stays scoped in the gap register.
    kprintln!("");
    kprintln!("--- compositor selftests (pixels are authority, the scanout is a bound) ---");
    match kernel_core::compositor::compositor_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!(
                "[compositor] ALL {} COMPOSITION-CONTRACT INVARIANTS HOLD",
                n
            );
            kprintln!(
                "[boot] compositor suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("compositor")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[compositor] FAILED at composition-contract invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(600 + idx as i32);
        }
    }

    // Input routing and the cursor plane (ALET-P2-021, ADR-079): the input path is ONE
    // session, focus is ONE surface, the owner alone drains, the cursor is the
    // compositor's own — and a keystroke is not a pixel.
    kprintln!("");
    kprintln!("--- input selftests (focus is authority, the cursor is the compositor's) ---");
    match kernel_core::compositor::input_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[input] ALL {} INPUT-ROUTING INVARIANTS HOLD", n);
            kprintln!(
                "[boot] input suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("input")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[input] FAILED at input-routing invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(660 + idx as i32);
        }
    }

    // Lethe (REQ-ML-007, ADR-165): the resident performance advisor for the power/performance
    // contract - a frozen integer model (two decision trees, ALTH1) consulted by the advised
    // governor path. The suite proves the advisory discipline on the live path: with Lethe
    // present the overclock band stays authority-only and demanded silicon is never parked;
    // with the advisor absent or abstaining the advised path is bit-identical to the ADR-076
    // baseline governor; every way the blob can be wrong is a named refusal; and parity with
    // the trainer is a committed fixture replayed through the live observer.

    // ADR-167 — stand the watch before the ring-3 run, so real timer interrupts drive it.
    {
        use kernel_core::pm::{OperatingPoint, PmEngine};
        const LADDER: [OperatingPoint; 4] = [
            OperatingPoint {
                khz: 600_000,
                mv: 700,
            },
            OperatingPoint {
                khz: 1_200_000,
                mv: 800,
            },
            OperatingPoint {
                khz: 1_800_000,
                mv: 900,
            },
            OperatingPoint {
                khz: 2_400_000,
                mv: 1_050,
            },
        ];
        let mut pm = PmEngine::new(0x5E1F_0080);
        match pm.register_domain(0, &LADDER, 1_800_000, 2_400_000, 95_000) {
            Ok(()) => {
                let stood = kernel_core::lethed::resident::commission(
                    pm,
                    kernel_core::lethed::Cadence::default(),
                    kernel_core::lethe::BUNDLED_ADVISOR,
                );
                kprintln!(
                    "[lethed] watch commissioned: {} (1 domain, 4-point ladder, nominal 1.8 GHz)",
                    stood
                );
            }
            Err(e) => kprintln!("[lethed] watch NOT commissioned: {:?}", e),
        }
    }
    kprintln!("");
    kprintln!("--- lethe advisor selftests (the power governor learns) ---");
    match kernel_core::lethe::Advisor::load(kernel_core::lethe::BUNDLED_ADVISOR) {
        Ok(a) => kprintln!(
            "[lethe] bundled advisor: {} freq nodes, {} idle nodes, worst case {} node visits per walk",
            a.shape().0,
            a.shape().1,
            a.shape().2
        ),
        Err(e) => kprintln!("[lethe] bundled advisor REFUSED: {:?}", e),
    }
    match kernel_core::lethe::lethe_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[lethe] ALL {} LETHE ADVISOR INVARIANTS HOLD", n);
            kprintln!(
                "[boot] lethe suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("lethe")
            );
        }
        Err((idx, name)) => {
            kprintln!("[lethe] FAILED at lethe invariant {}: {}", idx, name);
            semihosting::exit(580 + idx as i32);
        }
    }

    // ADR-166 - the advisor takes the WATCH. The resident governor runs on the clock: one
    // domain per tick, demand MEASURED from real accounting, a cadence that refuses a replayed
    // or berserk timer by name, and a thermal ceiling that outranks the model for the whole
    // cooldown. It mints no grant, so the overclock band is unreachable by construction.
    kprintln!("");
    kprintln!("--- lethed resident governor selftests (the advisor takes the watch) ---");
    match kernel_core::lethed::lethed_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[lethed] ALL {} RESIDENT GOVERNOR INVARIANTS HOLD", n);
            kprintln!(
                "[boot] lethed suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("lethed")
            );
        }
        Err((idx, name)) => {
            kprintln!("[lethed] FAILED lethed invariant {}: {}", idx, name);
            semihosting::exit(620 + idx as i32);
        }
    }

    // reorder tasks whose effective priority is already equal, and nothing else. So the suite proves
    // the advisory property itself — an abstaining model schedules bit-identically to the model-free
    // kernel, and priority is never traded for risk — alongside exact parity with the trainer and a
    // NAMED refusal for every way a blob can be wrong. The printed invariant NAME is the
    // authoritative diagnosis; the exit code is a coarse index on top of it.
    kprintln!("");
    kprintln!("--- risk-advisor selftests (a frozen integer forest, advisory only) ---");
    match kernel_core::mlrisk::RiskAdvisor::load(kernel_core::mlrisk::BUNDLED_MODEL) {
        Ok(m) => kprintln!(
            "[mlrisk] bundled forest: {} trees, {} nodes, worst case {} compares per advice",
            m.trees(),
            m.nodes(),
            m.worst_case_compares()
        ),
        // Absence is NAMED, never silent: the kernel says which check refused the blob and carries
        // on with its deterministic policy (the suite below then fails on this same load).
        Err(e) => kprintln!("[mlrisk] bundled forest REFUSED: {:?}", e),
    }
    match kernel_core::mlrisk::mlrisk_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[mlrisk] ALL {} RISK-ADVISOR INVARIANTS HOLD", n);
            kprintln!(
                "[boot] mlrisk suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("mlrisk")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[mlrisk] FAILED at risk-advisor invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(150 + idx as i32);
        }
    }

    // The forest under LOAD, on this machine, with this machine's own clock: what an advice costs,
    // and what the advice actually changes about a schedule. Timings are REPORTED; only the
    // scale-invariant properties gate the boot (REQ-ML-002, ADR-056).
    if STORMS_AT_BOOT {
        kprintln!("[mlrisk-stress] heap before: {} B used", heap::used_bytes());
        match kernel_core::mlrisk::RiskAdvisor::load(kernel_core::mlrisk::BUNDLED_MODEL) {
            Ok(model) => {
                let advices = kernel_core::mlrisk_stress::BOOT_ADVICES;
                let tasks = kernel_core::mlrisk_stress::BOOT_TASKS;
                match kernel_core::mlrisk_stress::stress_suite(
                    advices,
                    tasks,
                    |a, t| kernel_core::mlrisk_stress::measure::<ActiveHal>(&model, a, t),
                    |a| {
                        kernel_core::mlrisk_stress::advice_stress::<ActiveHal>(
                            &model,
                            a,
                            0,
                            kernel_core::mlrisk_stress::HOT_SEED,
                        )
                    },
                    |n, passed, name| {
                        if passed {
                            kprintln!("  [pass {:>2}] {}", n, name);
                        } else {
                            kprintln!("  [FAIL {:>2}] {}", n, name);
                        }
                    },
                ) {
                    Ok((r, n)) => {
                        kprintln!(
                            "[mlrisk-stress] {} advices in {} ns => {} ps/advice, {} advices/s",
                            r.hot.advices,
                            r.hot.ns_total,
                            r.hot.ps_per_advice,
                            r.hot.per_second()
                        );
                        kprintln!(
                        "[mlrisk-stress] in-box census: {} low / {} elevated / {} abstain ({} from the conformal band)",
                        r.hot.low,
                        r.hot.elevated,
                        r.hot.abstain,
                        r.hot.band_abstain
                    );
                        kprintln!(
                            "[mlrisk-stress] out-of-box arrivals: {} of {} => {} abstain",
                            r.mixed.out_of_range,
                            r.mixed.advices,
                            r.mixed.abstain
                        );
                        kprintln!(
                        "[mlrisk-stress] schedule all-tied: {} tasks, {} decisive, {} positions move, plain {} ns vs advised {} ns",
                        r.tied.tasks,
                        r.tied.decisive,
                        r.tied.divergences,
                        r.tied.plain_ns,
                        r.tied.advised_ns
                    );
                        kprintln!(
                        "[mlrisk-stress] schedule 8 bands: {} tasks, {} decisive, {} positions move, plain {} ns vs advised {} ns",
                        r.banded.tasks,
                        r.banded.decisive,
                        r.banded.divergences,
                        r.banded.plain_ns,
                        r.banded.advised_ns
                    );
                        kprintln!(
                        "[mlrisk-stress] abstaining workload: {} tasks, {} positions move (must be 0)",
                        r.quiet.tasks,
                        r.quiet.divergences
                    );
                        kprintln!("[mlrisk-stress] ALL {} STRESS INVARIANTS HOLD", n);
                        kprintln!(
                            "[boot] mlrisk-stress suite: {} ms",
                            kernel_core::boottime::lap::<ActiveHal>("mlrisk-stress")
                        );
                        kprintln!("[mlrisk-stress] heap after: {} B used", heap::used_bytes());
                    }
                    Err((idx, name)) => {
                        kprintln!(
                            "[mlrisk-stress] FAILED at stress invariant {}: {}",
                            idx,
                            name
                        );
                        semihosting::exit(170 + idx as i32);
                    }
                }
            }
            // The load-time refusal above already said which check refused the blob; a kernel with no
            // model has nothing to stress, and that is not a failure of this gate.
            Err(_) => kprintln!("[mlrisk-stress] SKIPPED: no verified model to stress"),
        }
    }

    // The advisor takes up residence (REQ-ML-003, ADR-056). Everything above proved the *model*;
    // this proves the *machine consults it*. One verified forest is installed for the rest of this
    // boot, a commissioning workload is admitted through it — real feature derivation from live task
    // state, real margins, the real scheduler — and the counters it leaves behind are the ones
    // `mlstat` reports to a human at any later moment in the session.
    kprintln!("");
    kprintln!("--- resident risk advisor (the model the machine consults while it runs) ---");
    // The running machine's reclaimer (ADR-238): the eviction forest the console's idle loop asks
    // when the allocator reports pressure while background programs run.
    if kernel_core::reclaim::resident::install(kernel_core::reclaim::BUNDLED_RECLAIM_MODEL) {
        kprintln!("[reclaim] RESIDENT: eviction forest verified, consulted under live pressure");
    } else {
        kprintln!(
            "[reclaim] RESIDENT: eviction forest refused, model-free order under live pressure"
        );
    }
    if kernel_core::mlsched::resident::install(
        kernel_core::mlrisk::BUNDLED_MODEL,
        kernel_core::mlsched::SUITE_MACHINE,
    ) {
        match kernel_core::mlsched::resident::shape() {
            Some((trees, nodes, compares)) => kprintln!(
                "[mlsched] RESIDENT: {} trees, {} nodes, worst case {} compares per advice",
                trees,
                nodes,
                compares
            ),
            None => kprintln!("[mlsched] RESIDENT: shape unavailable"),
        }
    } else {
        // Named absence, never a silent model-free boot that looks like an advised one.
        kprintln!(
            "[mlsched] NO RESIDENT MODEL: {:?}",
            kernel_core::mlsched::resident::model_error()
        );
    }
    // The memory boundary (ADR-081): the allocator's own count goes to the resident service BEFORE
    // anything is admitted through it, and the boot log carries the reading the door will judge by.
    {
        let meter = kernel_core::mlsched::MemoryMeter {
            total_pages: frames::total_count() as u64,
            free_pages: frames::free_count() as u64,
        };
        match kernel_core::mlsched::resident::observe_memory(meter) {
            Ok(true) => kprintln!(
                "[mlsched] memory: {} of {} frames free - bounded admission ON",
                meter.free_pages,
                meter.total_pages
            ),
            Ok(false) => {
                kprintln!("[mlsched] memory: no resident service - bounded admission has no door")
            }
            Err(e) => kprintln!(
                "[mlsched] memory: the allocator's reading was refused: {:?}",
                e
            ),
        }
    }
    match kernel_core::mlsched::mlsched_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[mlsched] ALL {} LIVE-ADVISORY INVARIANTS HOLD", n);
            kprintln!(
                "[boot] mlsched suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("mlsched")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[mlsched] FAILED at live-advisory invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(190 + idx as i32);
        }
    }
    {
        let c = kernel_core::mlsched::commission(4_096, 7);
        kprintln!(
            "[mlsched] commissioning: {} tasks admitted over {} s of machine time ({} cell bins), {} refused at the memory boundary",
            c.admitted,
            c.span_secs,
            c.bins,
            c.refused
        );
        // A refusal during commissioning is a target that did not report its allocator, or a
        // workload sized past it - a boot failure either way, never a statistic (ADR-081).
        if c.refused != 0 {
            kprintln!(
                "[mlsched] FAILED: {} commissioning arrivals were refused at the memory boundary",
                c.refused
            );
            semihosting::exit(187);
        }
        kprintln!(
            "[mlsched] live census: {} advices — {} low / {} elevated / {} abstain ({} in band), {} out-of-box",
            c.stats.advices,
            c.stats.low,
            c.stats.elevated,
            c.stats.abstain,
            c.stats.band_abstain,
            c.stats.out_of_range
        );
        kprintln!(
            "[mlsched] watching: {} dispatches, {} finished / {} failed / {} evicted, {} ticks",
            c.stats.schedules,
            c.stats.finished,
            c.stats.failed,
            c.stats.evicted,
            c.stats.ticks
        );
        kprintln!(
            "[mlsched] continuity: span {} s, longest gap between advices {} s",
            c.stats.span_secs(),
            c.stats.max_gap_secs
        );
        // The claim that keeps this from being a demo: advice reordered equals and did nothing else.
        if !c.permutation {
            kprintln!(
                "[mlsched] FAILED: the advised drain was not a permutation of the model-free one"
            );
            semihosting::exit(189);
        }
        kprintln!(
            "[mlsched] advised drain is a permutation of the model-free one: {} tasks in, {} tasks out",
            c.admitted,
            c.admitted
        );
        kprintln!("[mlsched] the same numbers, as the console's `mlstat` renders them:");
        kernel_core::shell::report_risk_advisor(&mut |line: &str| kprintln!("  {}", line));
    }

    // Reclaim under pressure (REQ-ML-005 wired, ADR-082): the eviction-event forest verified by
    // the same loader as the risk forest, the policy proved on synthetic candidates, then a REAL
    // storm on this machine's own allocator - frames taken until the meter is under the
    // watermark, the reclaimer asked, every frame back, the free count restored EXACTLY.
    // The anomaly watch (ADR-242): the System-1 rate detector over the kernel's own counters,
    // proved on deterministic streams before the console feeds it live ones.
    kprintln!("");
    kprintln!("--- anomaly watch (the rate of what goes wrong, against its own baseline) ---");
    match kernel_core::anomaly::anomaly_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => kprintln!("[anomaly] ALL {} ANOMALY INVARIANTS HOLD", n),
        Err((idx, name)) => {
            kprintln!("[anomaly] FAILED at anomaly invariant {}: {}", idx, name);
            semihosting::exit(1170 + idx as i32);
        }
    }

    kprintln!("");
    kprintln!("--- reclaim under pressure (the allocator triggers, the policy chooses, the forest advises) ---");
    {
        let r = kernel_core::reclaim::Reclaimer::load(kernel_core::reclaim::BUNDLED_RECLAIM_MODEL);
        match r.model() {
            Some(m) => kprintln!(
                "[reclaim] forest: RESIDENT - {} trees, {} nodes (eviction-event model, same loader, same contract)",
                m.trees(),
                m.nodes()
            ),
            None => kprintln!("[reclaim] forest: REFUSED - {:?}", r.model_error()),
        }
    }
    match kernel_core::reclaim::reclaim_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[reclaim] ALL {} RECLAIM INVARIANTS HOLD", n);
            kprintln!(
                "[boot] reclaim suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("reclaim")
            );
        }
        Err((idx, name)) => {
            kprintln!("[reclaim] FAILED at reclaim invariant {}: {}", idx, name);
            semihosting::exit(700 + idx as i32);
        }
    }
    {
        let report = reclaim_storm();
        kprintln!(
            "[reclaim] storm: {} frames taken until pressure ({} of {} free), {} reclaimed, free restored to {} (was {})",
            report.taken,
            report.free_at_pressure,
            report.total,
            report.frames_reclaimed,
            report.free_after,
            report.free_before
        );
        if !report.holds() {
            kprintln!("[reclaim] FAILED: the storm did not come back to where it started");
            semihosting::exit(699);
        }
        kprintln!("[reclaim] storm: pressure entered and cleared, every frame back EXACTLY");
    }

    // Physical-memory invariants (aarch64 dev backend; separate from the shared spine suite).
    kprintln!("");
    kprintln!("--- memory-management selftests (physical frames) ---");
    match frames::selftest() {
        Ok(n) => {
            kprintln!("[mm] ALL {} MEMORY INVARIANTS HOLD", n);
            kprintln!(
                "[boot] mm suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("mm")
            );
        }
        Err((idx, name)) => {
            kprintln!("[mm] FAILED at memory invariant {}: {}", idx, name);
            semihosting::exit(40 + idx as i32);
        }
    }

    // What a device is allowed to touch (REQ-DRV-006, ADR-043). Every driver here hands a device a RAW
    // physical address; since bus-master was enabled (ADR-037) a wrong address is a device writing wherever
    // the number points. This is the software boundary the kernel can enforce without an IOMMU: a frame is
    // registered before any descriptor may name it, the kernel image is never a legal target, and an
    // address nobody registered is refused.
    kprintln!("");
    kprintln!("--- DMA-boundary selftests (what a device may be told about) ---");
    match kernel_core::dma::selftest(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[dma] ALL {} DMA-BOUNDARY INVARIANTS HOLD", n);
            kprintln!(
                "[boot] dma suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("dma")
            );
        }
        Err((idx, name)) => {
            kprintln!("[dma] FAILED at DMA invariant {}: {}", idx, name);
            semihosting::exit(240 + idx as i32);
        }
    }

    // Virtual memory: build page tables, enable the MMU, prove dynamic map/unmap (aarch64 only).
    kprintln!("");
    kprintln!("--- virtual-memory selftests (MMU: identity map + dynamic map/unmap) ---");
    match vm::selftest() {
        Ok(n) => {
            kprintln!("[vm] ALL {} VIRTUAL-MEMORY INVARIANTS HOLD", n);
            kprintln!(
                "[boot] vm suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("vm")
            );
        }
        Err((idx, name)) => {
            kprintln!("[vm] FAILED at vm invariant {}: {}", idx, name);
            semihosting::exit(60 + idx as i32);
        }
    }

    // EL0 user-mode: drop to unprivileged EL0 and prove the capability-gated syscall boundary
    // + hardware address-space isolation (aarch64 dev backend; requires the MMU, enabled above).
    kprintln!("");
    kprintln!(
        "--- user-mode selftests (EL0 privilege boundary: cap-gated syscall + isolation) ---"
    );
    match usermode::selftest() {
        Ok(n) => {
            kprintln!("[usermode] ALL {} EL0-BOUNDARY INVARIANTS HOLD", n);
            kprintln!(
                "[boot] usermode suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("usermode")
            );
        }
        Err((idx, name)) => {
            kprintln!("[usermode] FAILED at EL0 invariant {}: {}", idx, name);
            semihosting::exit(80 + idx as i32);
        }
    }

    // ADR-167 — the watch stood through the ring-3 run above, driven by REAL timer interrupts.
    // The gated claims are the contract's, not the numbers': every tick accounted for, no
    // contract refusal, and the governor range never left.
    match kernel_core::lethed::resident::census() {
        Some(c) if c.admitted > 0 && c.balances() && c.pm_refusals == 0 => {
            let idx = kernel_core::lethed::resident::point_index(0).unwrap_or(255);
            kprintln!(
                "[lethed] THE WATCH IS LIVE: {} of {} real timer IRQs admitted, {} consulted, \
                 {} warm-up, demand {}% measured, point index {} of nominal 2 ({} lock stand-downs)",
                c.admitted,
                c.offered,
                c.consulted_steps,
                c.warmup_steps,
                kernel_core::lethed::resident::demand(0).unwrap_or(255),
                idx,
                kernel_core::lethed::resident::contended()
            );
            if idx > 2 {
                kprintln!("[lethed] LIVE WATCH LEFT THE GOVERNOR RANGE");
                semihosting::exit(616);
            }
        }
        Some(c) => {
            kprintln!(
                "[lethed] THE WATCH IS NOT LIVE: offered {} admitted {} refusals {}",
                c.offered,
                c.admitted,
                c.pm_refusals
            );
            semihosting::exit(619);
        }
        None => {
            kprintln!("[lethed] THE WATCH IS NOT STANDING");
            semihosting::exit(619);
        }
    }

    // SMP: power on the other CPUs via PSCI and prove the cross-core substrate (REQ-SMP-002,
    // ADR-028). Skips green on a single-CPU machine (bare `cargo run`); the VM gate boots
    // `-smp 4` and asserts the invariant marker below. Before every device, as on the other targets:
    // a volume that holds a model is met there, and its products need the cores (ADR-283).
    kprintln!("");
    kprintln!(
        "--- SMP selftests (secondary bring-up + cross-core atomics/caps/IPI, real cores) ---"
    );
    match smp::selftest() {
        Ok(0) => {} // single-CPU machine — graceful skip, already logged
        Ok(n) => {
            kprintln!("[smp] ALL {} SMP INVARIANTS HOLD", n);
            kprintln!(
                "[boot] smp suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("smp")
            );
        }
        Err((idx, name)) => {
            kprintln!("[smp] FAILED at SMP invariant {}: {}", idx, name);
            semihosting::exit(140 + idx as i32);
        }
    }

    // virtio-blk: the first REAL hardware driver (REQ-DRV-001, ADR-023). Skips green when no disk is
    // attached (bare `cargo run`); the VM gate attaches one and asserts the invariant marker below.
    kprintln!("");
    kprintln!(
        "--- virtio-blk selftests (real driver: discovery + virtqueue I/O + journal over storage) ---"
    );
    match virtio::selftest() {
        Ok(0) => {} // no device attached — graceful skip, already logged
        Ok(n) => {
            kprintln!("[virtio] ALL {} VIRTIO-BLK INVARIANTS HOLD", n);
            kprintln!(
                "[boot] virtio suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("virtio")
            );
        }
        Err((idx, name)) => {
            kprintln!("[virtio] FAILED at virtio invariant {}: {}", idx, name);
            semihosting::exit(120 + idx as i32);
        }
    }

    // NVMe (REQ-DRV-009, ADR-223): a storage controller class real machines ship, found by PCI
    // class code, polled, DMA-gated. Skips green when none is attached; the VM gate attaches one.
    kprintln!("");
    kprintln!("--- nvme selftests (real PCI NVMe controller: admin + I/O queues + journal + filesystem) ---");
    match pci::nvme_selftest() {
        Ok(0) => {}
        Ok(n) => {
            kprintln!("[nvme] ALL {} NVME INVARIANTS HOLD", n);
            kprintln!(
                "[boot] nvme suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("nvme")
            );
        }
        Err((idx, name)) => {
            kprintln!("[nvme] FAILED at nvme invariant {}: {}", idx, name);
            semihosting::exit(1110 + idx as i32);
        }
    }

    // e1000 and AHCI (ADR-224..226): the same shared drivers as x86-64, BARs assigned here.
    kprintln!("");
    kprintln!(
        "--- e1000 selftests (real PCI Intel 8254x NIC: reset + rings + ARP over the wire) ---"
    );
    match pci::e1000_selftest() {
        Ok((0, _)) => {}
        Ok((n, dev)) => {
            // Kept for the console when there is no virtio-net (ADR-235).
            if let Some(dev) = dev {
                // SAFETY: boot path, single-threaded, before any other context can reach the
                // static.
                unsafe { crate::netstatic::keep_e1000(dev) };
            }
            kprintln!("[e1000] ALL {} E1000 INVARIANTS HOLD", n);
            kprintln!(
                "[boot] e1000 suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("e1000")
            );
        }
        Err((idx, name)) => {
            kprintln!("[e1000] FAILED at e1000 invariant {}: {}", idx, name);
            semihosting::exit(1140 + idx as i32);
        }
    }
    // e1000e (REQ-DRV-013, ADR-254): the same driver over an 82574L, on its own user network.
    kprintln!("");
    kprintln!("--- e1000e selftests (real PCI 82574L: same driver, ARP + ICMP + DHCP + TCP) ---");
    match pci::e1000e_selftest() {
        Ok(0) => {}
        Ok(n) => {
            kprintln!("[e1000e] ALL {} E1000E INVARIANTS HOLD", n);
            kprintln!(
                "[boot] e1000e suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("e1000e")
            );
        }
        Err((idx, name)) => {
            kprintln!("[e1000e] FAILED at e1000e invariant {}: {}", idx, name);
            semihosting::exit(1180 + idx as i32);
        }
    }
    kprintln!("");
    kprintln!("--- ahci selftests (real PCI AHCI controller: identify + read boot disk + scratch suite) ---");
    match pci::ahci_selftest() {
        Ok(0) => {}
        Ok(n) => {
            kprintln!("[ahci] ALL {} AHCI INVARIANTS HOLD", n);
            kprintln!(
                "[boot] ahci suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("ahci")
            );
        }
        Err((idx, name)) => {
            kprintln!("[ahci] FAILED at ahci invariant {}: {}", idx, name);
            semihosting::exit(1150 + idx as i32);
        }
    }
    // xHCI (REQ-DRV-012, ADR-253): the USB host controller and a boot keyboard on it.
    kprintln!("");
    kprintln!(
        "--- xhci selftests (real PCI xHCI controller: enumerate + configure a USB keyboard) ---"
    );
    match pci::xhci_selftest() {
        Ok(0) => {}
        Ok(n) => {
            kprintln!("[xhci] ALL {} XHCI INVARIANTS HOLD", n);
            kprintln!(
                "[boot] xhci suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("xhci")
            );
        }
        Err((idx, name)) => {
            kprintln!("[xhci] FAILED at xhci invariant {}: {}", idx, name);
            semihosting::exit(1160 + idx as i32);
        }
    }
    // HD Audio (REQ-DRV-017, ADR-258): the controller, a codec's output path, a tone played.
    kprintln!("");
    kprintln!("--- hda selftests (real PCI HD Audio controller: codec walk + a tone on the output stream) ---");
    match pci::hda_selftest() {
        Ok(0) => {}
        Ok(n) => {
            kprintln!("[hda] ALL {} HDA INVARIANTS HOLD", n);
            kprintln!(
                "[boot] hda suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("hda")
            );
        }
        Err((idx, name)) => {
            kprintln!("[hda] FAILED at hda invariant {}: {}", idx, name);
            semihosting::exit(1190 + idx as i32);
        }
    }
    // An interactive machine keeps the first USB boot keyboard as console input (ADR-256).
    #[cfg(feature = "interactive")]
    if let Some(input) = pci::xhci_keep() {
        let kept = if input.is_bound() {
            "USB keyboard kept as console input"
        } else {
            "USB controller kept: no keyboard yet"
        };
        // SAFETY: boot path, single-threaded, before any other context can reach the static.
        unsafe { crate::usbkbd::keep(input) };
        kprintln!("[xhci] {}", kept);
    }

    // Filesystem: the named-object namespace over the journaled block store (REQ-FS-001, ADR-035).
    // The namespace is arch-independent, so every target proves the SAME behaviors over a RAM-disk
    // device — and on this target `virtio::selftest` above additionally proves them over the REAL
    // virtio-blk driver, which is what makes the crash-atomicity claim a hardware claim.
    kprintln!("");
    kprintln!(
        "--- filesystem selftests (named objects over the journal: atomic create/remove) ---"
    );
    let mut disk = kernel_core::storage::MemBlockDevice::new(kernel_core::fs::FILE_DATA_START + 64);
    match kernel_core::fs::selftest_on(&mut disk, |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[fs] ALL {} FILESYSTEM INVARIANTS HOLD", n);
            kprintln!(
                "[boot] fs suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("fs")
            );
        }
        Err((idx, name)) => {
            kprintln!("[fs] FAILED at filesystem invariant {}: {}", idx, name);
            semihosting::exit(160 + idx as i32);
        }
    }

    // Durable store: the OS REMEMBERS (REQ-STOR-003, ADR-038). The spine was rebuilt in RAM every
    // boot; now it is encoded into one filesystem object, updated in ONE atomic transaction, and
    // re-verified against each entity's content address on load — a flipped bit is a refusal, not
    // silently-accepted state. Proved here over a RAM disk on every target.
    kprintln!("");
    kprintln!(
        "--- durable-store selftests (the spine survives: content-verified, atomically saved) ---"
    );
    let mut store_disk =
        kernel_core::storage::MemBlockDevice::new(kernel_core::fs::FILE_DATA_START + 64);
    match kernel_core::persist::selftest_on(&mut store_disk, |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[persist] ALL {} DURABLE-STORE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] persist suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("persist")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[persist] FAILED at durable-store invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(200 + idx as i32);
        }
    }

    // Long-running soak (ALET-P2-009, ADR-063): lifecycles under REPETITION — journal
    // transactions, namespace mutations, capability grants, task generations — on THIS machine's
    // own clock and heap meter. What gates is scale-free; what prints is this machine's truth:
    // throughput numbers are reported, never gated (QEMU-TCG nanoseconds are an emulator's), and
    // the heap line keeps the suite's own cost on this never-freeing heap a measured fact. The
    // journal phase's allocation-free claim is gated exactly where the meter can see it.
    if STORMS_AT_BOOT {
        kprintln!("");
        kprintln!("--- soak selftests (lifecycles under repetition: storage, grants, tasks) ---");
        {
            fn heap_meter() -> u64 {
                crate::heap::used_bytes() as u64
            }
            let before = heap_meter();
            match kernel_core::soak::soak_suite(
                kernel_core::soak::BOOT_LOAD,
                |load| {
                    kernel_core::soak::campaign::<ActiveHal>(
                        load,
                        Some(&(heap_meter as fn() -> u64)),
                    )
                },
                |n, passed, name| {
                    if passed {
                        kprintln!("  [pass {:>2}] {}", n, name);
                    } else {
                        kprintln!("  [FAIL {:>2}] {}", n, name);
                    }
                },
            ) {
                Ok((r, n)) => {
                    kprintln!(
                    "[soak] journal: {} txs ({} verifies, {} recovers replayed) in {} ms => {} tx/s",
                    r.journal.txs,
                    r.journal.verifies,
                    r.journal.recovers_replayed,
                    r.journal.ns_total / 1_000_000,
                    r.journal.txs_per_second()
                );
                    kprintln!(
                    "[soak] namespace: {} ops, every one audited => {} ops/s, {} survivors re-mounted",
                    r.fs.ops,
                    r.fs.ops_per_second(),
                    r.fs.final_survivors
                );
                    kprintln!(
                    "[soak] grants: {} cycles, {}/{} unauthorized refused, {}/{} revoked accesses refused",
                    r.grants.cycles,
                    r.grants.unauthorized_refused,
                    r.grants.unauthorized_attempted,
                    r.grants.revoked_refused,
                    r.grants.revoked_attempted
                );
                    kprintln!(
                        "[soak] tasks: {} generations, {} priority dispatches, each exactly-once",
                        r.tasks.generations,
                        r.tasks.priority_dispatched
                    );
                    kprintln!(
                        "[soak] heap: {} B used by the whole campaign (bump allocator never frees)",
                        heap_meter().saturating_sub(before)
                    );
                    kprintln!("[soak] ALL {} SOAK INVARIANTS HOLD", n);
                    kprintln!(
                        "[boot] soak suite: {} ms",
                        kernel_core::boottime::lap::<ActiveHal>("soak")
                    );
                }
                Err((idx, name)) => {
                    kprintln!("[soak] FAILED at soak invariant {}: {}", idx, name);
                    semihosting::exit(400 + idx as i32);
                }
            }
        }
    }

    // The machine measures itself (ALET-P2-010, ADR-064, REQ-PERF-002): the five load-bearing
    // paths — authority checks, capability-checked delivery, journal commits, scheduler
    // dispatches, console formatting — measured on THIS machine's own clock through the shared
    // Hal seam. Throughput is REPORTED, never gated (emulation timing is an emulator's); what
    // gates is everything structural: work really done, authority unbroken, commits read back,
    // steady state not first-touch setup, exactly-fair dispatch, byte-exact console arithmetic,
    // a rerun performing IDENTICAL work, and — the GUI half — the summary rendered GLYPH-EXACT
    // onto real framebuffer pages, wrap and scroll contracts included. The serial log above is
    // the TUI half of that claim.
    if STORMS_AT_BOOT {
        kprintln!("");
        kprintln!("--- benchmark selftests (this machine measures itself) ---");
        {
            let mut bench_pages: alloc::vec::Vec<usize> =
                alloc::vec::Vec::with_capacity(kernel_core::bench::FB_PAGES);
            for _ in 0..kernel_core::bench::FB_PAGES {
                match crate::frames::alloc_zeroed() {
                    Some(f) => bench_pages.push(f.addr()),
                    None => break,
                }
            }
            match kernel_core::bench::bench_suite::<ActiveHal>(
                kernel_core::bench::BOOT_LOAD,
                &bench_pages,
                |line| kprintln!("{}", line),
                |n, passed, name| {
                    if passed {
                        kprintln!("  [pass {:>2}] {}", n, name);
                    } else {
                        kprintln!("  [FAIL {:>2}] {}", n, name);
                    }
                },
            ) {
                Ok((_report, n)) => {
                    kprintln!("[bench] ALL {} BENCHMARK INVARIANTS HOLD", n);
                    kprintln!(
                        "[boot] bench suite: {} ms",
                        kernel_core::boottime::lap::<ActiveHal>("bench")
                    );
                    kprintln!("[bench] GUI half: the same numbers were proved ON THE FRAMEBUFFER");
                }
                Err((idx, name)) => {
                    kprintln!("[bench] FAILED at benchmark invariant {}: {}", idx, name);
                    semihosting::exit(420 + idx as i32);
                }
            }
        }
    }

    // The cross-reboot claim, on REAL hardware (REQ-STOR-003, ADR-038). The persistent medium is the
    // SECOND disk: the scratch one above was reformatted by the destructive suites, this one is never
    // wiped. The boot gate boots twice against the same image file, so the second boot must FIND and
    // verify what the first wrote — the difference between "the OS can write" and "the OS remembers".
    kprintln!("");
    match virtio::persistent_device() {
        Some(mut medium) => match kernel_core::persist::open_and_witness(&mut medium) {
            Ok((boot, verified)) => kprintln!(
                "[persist] PERSISTENT MEDIUM: boot #{}, {} entities verified from earlier boots",
                boot,
                verified
            ),
            Err(e) => {
                kprintln!("[persist] PERSISTENT MEDIUM FAILED: {:?}", e);
                semihosting::exit(210);
            }
        },
        None => kprintln!("[persist] no persistent medium attached (skipped)"),
    }

    // Custody crosses the platform boundary (ALET-P1-034, ADR-072). The vault root arrives over
    // the firmware configuration channel - NOT from the caller, and never from the disk it
    // protects. Absent or malformed delivery is a NAMED fact; the machine continues without the
    // vault rather than pretending custody happened.
    kprintln!("");
    match virtio::persistent_device() {
        Some(mut medium) => {
            let mut bus = fwcfg::FwCfgMmio::new();
            let delivery = kernel_core::bootroot::deliver(&mut bus);
            kprintln!("[vault] {}", delivery.describe());
            if let kernel_core::bootroot::RootDelivery::Malformed(n) = &delivery {
                kprintln!(
                    "[vault] declared size: {} bytes (custody accepts exactly {})",
                    n,
                    kernel_core::bootroot::ROOT_LEN
                );
            }
            if matches!(delivery, kernel_core::bootroot::RootDelivery::Delivered(_)) {
                match kernel_core::bootroot::boot_suite(
                    &mut medium,
                    &delivery,
                    |n, passed, name| {
                        if passed {
                            kprintln!("  [pass {:>2}] {}", n, name);
                        } else {
                            kprintln!("  [FAIL {:>2}] {}", n, name);
                        }
                    },
                ) {
                    Ok(n) => {
                        kprintln!("[vault] ALL {} CUSTODY-DELIVERY INVARIANTS HOLD", n);
                        kprintln!(
                            "[boot] vault suite: {} ms",
                            kernel_core::boottime::lap::<ActiveHal>("vault")
                        );
                    }
                    Err((idx, name)) => {
                        kprintln!(
                            "[vault] FAILED at custody-delivery invariant {}: {}",
                            idx,
                            name
                        );
                        semihosting::exit(460 + idx as i32);
                    }
                }
            }
        }
        None => kprintln!("[vault] no persistent medium attached (skipped)"),
    }

    // Networking (REQ-NET-001/002, ADR-041): the first real slice — a virtio-net device, and enough
    // protocol to prove the path against something that ANSWERS. A transmit-only driver proves nothing, so
    // the suite ARPs QEMU's gateway and pings it: the reply must carry the address asked about, and the
    // echo must come back with matching id, sequence and payload, its checksums verified.
    kprintln!("");
    kprintln!("--- network selftests (virtio-net: ARP-cache + ICMP echo + UDP-DHCP discovery against the gateway) ---");
    match virtio::network_device() {
        None => kprintln!("[net] no network device attached (skipped)"),
        Some(Err(e)) => {
            kprintln!("[net] device init FAILED: {:?}", e);
            semihosting::exit(220);
        }
        Some(Ok(net)) => match kernel_core::virtionet::net_suite(net, |n, passed, name| {
            if passed {
                kprintln!("  [pass {:>2}] {}", n, name);
            } else {
                kprintln!("  [FAIL {:>2}] {}", n, name);
            }
        }) {
            Ok((n, dev)) => {
                kprintln!("[net] ALL {} NETWORK INVARIANTS HOLD", n);
                let a = dev.addressing();
                let (ip, gw) = (a.ip, a.gateway);
                kprintln!(
                    "[net] lease {}.{}.{}.{} via {}.{}.{}.{} for {} s (dhcp {})",
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3],
                    gw[0],
                    gw[1],
                    gw[2],
                    gw[3],
                    a.lease_secs.unwrap_or(0),
                    if a.leased {
                        "acknowledged"
                    } else {
                        "not taken"
                    }
                );
                kprintln!(
                    "[boot] net suite: {} ms",
                    kernel_core::boottime::lap::<ActiveHal>("net")
                );
                // Keep the device the suite just proved (ADR-140): a kernel that proves
                // its network and then drops it has no network.
                // SAFETY: boot path, single-threaded, before any other context can reach
                // the static.
                unsafe { crate::netstatic::keep(dev) };
            }
            Err((idx, name)) => {
                kprintln!("[net] FAILED at network invariant {}: {}", idx, name);
                semihosting::exit(220 + idx as i32);
            }
        },
    }

    // TCP (REQ-NET-004, ADR-138): the transport every protocol a browser needs sits on, proved as
    // BYTES (the wire: checksum over the pseudo-header, an offset that cannot lie, wrapping
    // sequence arithmetic) and as a STATE MACHINE (the connection: what is acceptable, what an
    // acknowledgement means, when a segment is retransmitted, and when a peer is declared gone).
    // Neither half touches the NIC, so both hold on a machine with no network attached.
    kprintln!("");
    kprintln!(
        "--- tcp wire selftests (segments parsed fail-closed, built with a correct checksum) ---"
    );
    match kernel_core::tcp::tcp_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[tcp] ALL {} TCP-WIRE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] tcp suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("tcp")
            );
        }
        Err((idx, name)) => {
            kprintln!("[tcp] FAILED at tcp-wire invariant {}: {}", idx, name);
            semihosting::exit(720 + idx as i32);
        }
    }

    kprintln!("");
    kprintln!("--- tcp connection selftests (a bounded state machine against a hostile peer) ---");
    match kernel_core::tcpsuite::tcpconn_suite(
        &mut || crate::heap::used_bytes(),
        |n, passed, name| {
            if passed {
                kprintln!("  [pass {:>2}] {}", n, name);
            } else {
                kprintln!("  [FAIL {:>2}] {}", n, name);
            }
        },
    ) {
        Ok(n) => {
            kprintln!("[tcpconn] ALL {} TCP-CONNECTION INVARIANTS HOLD", n);
            kprintln!(
                "[boot] tcpconn suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("tcpconn")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[tcpconn] FAILED at tcp-connection invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(740 + idx as i32);
        }
    }

    kprintln!("");
    kprintln!("--- inference engine selftests (a transformer in integers, a model file read as hostile) ---");
    match kernel_core::infersuite::infer_suite(
        &crate::smp::CREW,
        &mut || crate::heap::used_bytes(),
        |n, passed, name| {
            if passed {
                kprintln!("  [pass {:>2}] {}", n, name);
            } else {
                kprintln!("  [FAIL {:>2}] {}", n, name);
            }
        },
    ) {
        Ok(n) => {
            kprintln!("[infer] ALL {} INFERENCE-ENGINE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] infer suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("infer")
            );
        }
        Err((idx, name)) => {
            kprintln!("[infer] FAILED at inference invariant {}: {}", idx, name);
            semihosting::exit(1210 + idx as i32);
        }
    }

    kprintln!("");
    kprintln!(
        "--- tcp pump selftests (where a connection meets a link: bounded, never overflowing) ---"
    );
    match kernel_core::tcpnet::tcpnet_suite(&mut || crate::heap::used_bytes(), |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[tcpnet] ALL {} TCP-PUMP INVARIANTS HOLD", n);
            kprintln!(
                "[boot] tcpnet suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("tcpnet")
            );
        }
        Err((idx, name)) => {
            kprintln!("[tcpnet] FAILED at tcp-pump invariant {}: {}", idx, name);
            semihosting::exit(760 + idx as i32);
        }
    }

    // What a neighbour must not guess or forge (ADR-265): the keyed initial sequence number, local
    // port and DNS id, and the ARP reply check every NIC driver uses.
    kprintln!("");
    kprintln!("--- network-guard selftests (keyed numbers, believable ARP answers) ---");
    match kernel_core::netguard::netguard_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[netguard] ALL {} NETWORK-GUARD INVARIANTS HOLD", n);
            kprintln!(
                "[boot] netguard suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("netguard")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[netguard] FAILED at network-guard invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(1200 + idx as i32);
        }
    }

    // The TLS 1.3 KEY SCHEDULE (REQ-SEC-TLS-001, ADR-141, Lethe stage N2's first rung): HKDF over
    // the SHA-256 this kernel already proves, and the ordered schedule RFC 8446 specifies. The
    // order is the security argument - a traffic secret derived before the key exchange was mixed
    // in is a key derived from zeros that looks exactly like a correct one.
    kprintln!("");
    kprintln!("--- key-derivation selftests (HKDF + the TLS 1.3 schedule: ordered, bounded) ---");
    match kernel_core::hkdf::hkdf_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[hkdf] ALL {} KEY-DERIVATION INVARIANTS HOLD", n);
            kprintln!(
                "[boot] hkdf suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("hkdf")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[hkdf] FAILED at key-derivation invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(780 + idx as i32);
        }
    }

    // The KEY EXCHANGE (REQ-SEC-TLS-002, ADR-142, Lethe stage N2's second rung): RFC 7748's
    // Montgomery ladder, with the small-order refusal RFC 8446 requires. A peer that sends a
    // point of small order is trying to make both sides agree on a key it already knows; an
    // implementation that returns the all-zero secret has handed the caller a working, worthless
    // key.
    kprintln!("");
    kprintln!("--- key-exchange selftests (X25519: RFC 7748 vectors, small-order refused) ---");
    match kernel_core::x25519::x25519_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[x25519] ALL {} KEY-EXCHANGE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] x25519 suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("x25519")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[x25519] FAILED at key-exchange invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(800 + idx as i32);
        }
    }

    // The TLS 1.3 RECORD LAYER (REQ-SEC-TLS-003, ADR-143, stage N2's third rung): the AEAD this
    // kernel already proves, under a sequence-numbered nonce, with the header as associated data
    // and the real content type INSIDE the encryption. Almost every way to get a record layer
    // wrong is silent, so each one is an invariant here.
    kprintln!("");
    kprintln!("--- record-layer selftests (TLS 1.3 records: sequenced, authenticated, padded) ---");
    match kernel_core::tlsrecord::tlsrecord_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[tlsrecord] ALL {} RECORD-LAYER INVARIANTS HOLD", n);
            kprintln!(
                "[boot] tlsrecord suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("tlsrecord")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[tlsrecord] FAILED at record-layer invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(820 + idx as i32);
        }
    }

    // The TLS 1.3 HANDSHAKE (REQ-SEC-TLS-004, ADR-144, stage N2's fourth rung). The rung that
    // matters most here is a REFUSAL: this client cannot reach application traffic without a
    // certificate verifier, and the only verifier this kernel ships refuses everything. A
    // handshake that completed without checking who it is talking to would look encrypted and
    // protect nothing, so the suite proves that no sequence of messages reaches traffic keys.
    kprintln!("");
    kprintln!("--- handshake selftests (TLS 1.3: ordered, downgrade-checked, fail-closed) ---");
    match kernel_core::tlshandshake::tlshandshake_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[tlshandshake] ALL {} HANDSHAKE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] tlshandshake suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("tlshandshake")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[tlshandshake] FAILED at handshake invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(840 + idx as i32);
        }
    }

    // SHA-512 and Ed25519 VERIFICATION (REQ-SEC-TLS-005, ADR-145): the half of a certificate
    // verifier that checks signatures. Verification only - a TLS client checks signatures and
    // never makes them, so there is no private-key path in this kernel at all.
    kprintln!("");
    kprintln!("--- digest selftests (SHA-512: FIPS 180-4 vectors, padding boundaries) ---");
    match kernel_core::sha512::sha512_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[sha512] ALL {} DIGEST INVARIANTS HOLD", n);
            kprintln!(
                "[boot] sha512 suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("sha512")
            );
        }
        Err((idx, name)) => {
            kprintln!("[sha512] FAILED at digest invariant {}: {}", idx, name);
            semihosting::exit(860 + idx as i32);
        }
    }

    kprintln!("");
    kprintln!("--- signature selftests (Ed25519 verification: RFC 8032, malleability refused) ---");
    match kernel_core::ed25519::ed25519_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[ed25519] ALL {} SIGNATURE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] ed25519 suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("ed25519")
            );
        }
        Err((idx, name)) => {
            kprintln!("[ed25519] FAILED at signature invariant {}: {}", idx, name);
            semihosting::exit(880 + idx as i32);
        }
    }

    // The CERTIFICATE READER (REQ-SEC-TLS-006, ADR-146): a DER reader that refuses rather than
    // reads. Certificate parsers are where TLS clients get compromised, and the historical
    // failures are all one shape - a parser that reads what a length CLAIMS instead of refusing
    // what the buffer cannot hold.
    kprintln!("");
    kprintln!(
        "--- certificate selftests (DER: bounded depth, minimal lengths, named refusals) ---"
    );
    match kernel_core::x509::x509_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[x509] ALL {} CERTIFICATE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] x509 suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("x509")
            );
        }
        Err((idx, name)) => {
            kprintln!("[x509] FAILED at certificate invariant {}: {}", idx, name);
            semihosting::exit(900 + idx as i32);
        }
    }

    // The PINNED VERIFIER (REQ-SEC-TLS-007, ADR-147): the first PeerVerifier that can say yes,
    // and it says yes to exactly one shape - a leaf signed DIRECTLY by one pinned Ed25519 root,
    // speaking for the expected name, inside its window at a time the caller supplies. The
    // signature is checked FIRST: nothing in an unsigned document is read as a fact.
    kprintln!("");
    kprintln!("--- trust selftests (pinned root: signature first, then window, then name) ---");
    match kernel_core::trust::trust_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[trust] ALL {} TRUST INVARIANTS HOLD", n);
            kprintln!(
                "[boot] trust suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("trust")
            );
        }
        Err((idx, name)) => {
            kprintln!("[trust] FAILED at trust invariant {}: {}", idx, name);
            semihosting::exit(920 + idx as i32);
        }
    }

    // THE WALL CLOCK (REQ-SEC-TLS-008, ADR-148): the platform reads a time for itself. ADR-147's
    // verifier refuses a time of zero because this kernel had no clock; now the PL031 real-time clock
    // is read, checked for plausibility (a clock that says 1970 is the absence of a clock wearing
    // a number), and its reading builds the verifier that judges the pinned fixture - the first
    // certificate this kernel judges at a time it read itself.
    kprintln!("");
    kprintln!(
        "--- clock selftests (PL031 real-time clock: plausible, monotonic, verifier-ready) ---"
    );
    let wall_clock = rtc::Pl031::new();
    match kernel_core::clock::WallClock::read_utc(&wall_clock) {
        Ok(t) => {
            let (y, mo, d, h, mi, s) = kernel_core::clock::civil_from_unix(t);
            kprintln!(
                "[clock] platform time: {:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z ({} s since the epoch)",
                y, mo, d, h, mi, s, t
            );
        }
        Err(e) => kprintln!("[clock] platform clock: {:?}", e),
    }
    match kernel_core::clock::clock_suite(&wall_clock, |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[clock] ALL {} CLOCK INVARIANTS HOLD", n);
            kprintln!(
                "[boot] clock suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("clock")
            );
        }
        Err((idx, name)) => {
            kprintln!("[clock] FAILED at clock invariant {}: {}", idx, name);
            semihosting::exit(940 + idx as i32);
        }
    }

    // AN ENTROPY SOURCE (REQ-SEC-TLS-011, ADR-153): the bytes a key must be made of. virtio-rng,
    // behind a contract that fills a buffer entirely or refuses by name; every draw checked for the
    // failure modes a broken device actually has (all one value, the same answer twice, no answer).
    // The device is KEPT for the console's TLS keys; a machine without one says so and opens no
    // conversation.
    kprintln!("");
    kprintln!("--- entropy selftests (virtio-rng: fills, differs, not degenerate, DMA-gated) ---");
    match virtio::entropy_device() {
        None => kprintln!("[entropy] no entropy device attached (skipped; this console will open no TLS conversation)"),
        Some(Err(e)) => {
            kprintln!("[entropy] device init FAILED: {:?}", e);
            semihosting::exit(980);
        }
        Some(Ok(mut rng)) => {
            match kernel_core::entropy::entropy_suite(&mut rng, |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            }) {
                Ok(n) => {
            kprintln!("[entropy] ALL {} ENTROPY INVARIANTS HOLD", n);
            kprintln!("[boot] entropy suite: {} ms", kernel_core::boottime::lap::<ActiveHal>("entropy"));
        }
                Err((idx, name)) => {
                    kprintln!("[entropy] FAILED at entropy invariant {}: {}", idx, name);
                    semihosting::exit(980 + idx as i32);
                }
            }
            // SAFETY: the boot path, before the console exists; the device's queue is live.
            unsafe { netstatic::keep_entropy(rng) };
        }
    }

    // THE CONTENT RENDERER (REQ-WEB-004, ADR-158; Lethe stage N5): a bounded, fail-closed subset of
    // HTML into lines - headings, paragraphs, lists, preformatted text, links and the title; every
    // other tag invisible; script and style CONTENT dropped whole; nothing executed, nothing grown.
    kprintln!("");
    kprintln!("--- content selftests (HTML subset -> lines, bounded, nothing executed) ---");
    match kernel_core::content::content_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[content] ALL {} CONTENT INVARIANTS HOLD", n);
            kprintln!(
                "[boot] content suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("content")
            );
        }
        Err((idx, name)) => {
            kprintln!("[content] FAILED at content invariant {}: {}", idx, name);
            semihosting::exit(1040 + idx as i32);
        }
    }

    // DNS (REQ-NET-007, ADR-176): a name becomes an address. The resolver's reader is proved on
    // fixed messages at boot; the live query is the console's `resolve`, gated in dns-e2e.sh.
    kprintln!("");
    kprintln!("--- dns selftests (A-record query + bounded answer reader, no device) ---");
    match kernel_core::dns::dns_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[dns] ALL {} DNS INVARIANTS HOLD", n);
            kprintln!(
                "[boot] dns suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("dns")
            );
        }
        Err((idx, name)) => {
            kprintln!("[dns] FAILED at dns invariant {}: {}", idx, name);
            semihosting::exit(1060 + idx as i32);
        }
    }

    // LETHE'S POLICY CONTRACT (REQ-WEB-005, ADR-159; Lethe stage N6): HTTPS-first with plaintext
    // refused rather than rewritten, blocked hosts refused before lookup, no third-party requests
    // from the renderer, one fixed user agent, no site data kept, `forget` and an empty start.
    kprintln!("");
    kprintln!("--- policy selftests (Lethe's contract as invariants: refuse, never downgrade, remember nothing) ---");
    match kernel_core::policy::policy_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[policy] ALL {} POLICY INVARIANTS HOLD", n);
            kprintln!(
                "[boot] policy suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("policy")
            );
        }
        Err((idx, name)) => {
            kprintln!("[policy] FAILED at policy invariant {}: {}", idx, name);
            semihosting::exit(1050 + idx as i32);
        }
    }

    // THE BROWSER'S NAVIGATION MODEL (REQ-WEB-002, ADR-156; Lethe stage N4): URLs, the hosts a
    // person has chosen to trust, history, and the page a window shows. Nothing here touches a
    // wire; plaintext is refused rather than downgraded to, and an unpinned host is refused before
    // any address is dialed.
    kprintln!("");
    kprintln!("--- browser selftests (URL, host table, history, page render; no network) ---");
    match kernel_core::browser::browser_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[browser] ALL {} NAVIGATION INVARIANTS HOLD", n);
            kprintln!(
                "[boot] browser suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("browser")
            );
        }
        Err((idx, name)) => {
            kprintln!("[browser] FAILED at navigation invariant {}: {}", idx, name);
            semihosting::exit(1020 + idx as i32);
        }
    }

    // THE HTTP/1.1 CLIENT (REQ-WEB-001, ADR-155; Lethe stage N3): a GET that asks the peer to close,
    // and a response reader bounded by construction - every length the peer names is checked
    // against the bytes that arrived, two body boundaries are refused as ambiguous, and a body
    // longer than the caller's buffer is truncated and said to be, never grown into.
    kprintln!("");
    kprintln!("--- http selftests (GET builder + bounded response reader, no network) ---");
    match kernel_core::http::http_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[http] ALL {} HTTP INVARIANTS HOLD", n);
            kprintln!(
                "[boot] http suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("http")
            );
        }
        Err((idx, name)) => {
            kprintln!("[http] FAILED at http invariant {}: {}", idx, name);
            semihosting::exit(1000 + idx as i32);
        }
    }

    // THE JOIN (REQ-SEC-TLS-010, ADR-151): the handshake, the record layer and the TCP client
    // meet in one bounded pump, proved here over a link that is a test double with a stand-in
    // TLS server behind it. The request goes out protected only after the peer is verified, and
    // every deviation - a bad signature, a failed tag, data before Finished, a deaf peer, an
    // alert - is a refusal with a name.
    kprintln!("");
    kprintln!("--- tls client selftests (handshake + records + tcp, over a stand-in server) ---");
    match kernel_core::tlsclient::tlsclient_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[tlsclient] ALL {} TLS-CLIENT INVARIANTS HOLD", n);
            kprintln!(
                "[boot] tlsclient suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("tlsclient")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[tlsclient] FAILED at tls-client invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(960 + idx as i32);
        }
    }

    // Graphics (REQ-GFX-001): the first real slice — a virtio-gpu device, the 2D resource
    // lifecycle, and a display-info round trip against hardware that ANSWERS. The suite ends by
    // asking the device to flush a resource it already destroyed, so the lifecycle proof is the
    // DEVICE's own error grammar, not our bookkeeping.
    kprintln!("");
    kprintln!("--- graphics selftests (virtio-gpu: display info + 2D resource lifecycle) ---");
    let mut desktop_gpu: Option<virtio::Gpu> = None;
    match virtio::graphics_device() {
        None => kprintln!("[gpu] no graphics device attached (skipped)"),
        Some(Err(e)) => {
            kprintln!("[gpu] device init FAILED: {:?}", e);
            semihosting::exit(300);
        }
        Some(Ok(mut gpu)) => {
            // One boot-log line of fact before the suite: what the machine says it will display.
            // SAFETY: the device is live and owned here; GET_DISPLAY_INFO is read-only.
            match unsafe { gpu.get_display_info() } {
                Ok(scans) => {
                    for (i, s) in scans.iter().enumerate().filter(|(_, s)| s.enabled) {
                        kprintln!("[gpu] display {}: {}x{}", i, s.rect.width, s.rect.height);
                    }
                }
                Err(e) => kprintln!("[gpu] display info error: {:?}", e),
            }
            // The freeing heap's contract (ADR-198), over a scratch region lent from the heap.
            {
                let scratch = alloc::vec![0u8; 256 * 1024 + 4096];
                let base = (scratch.as_ptr() as usize).div_ceil(4096) * 4096;
                // SAFETY: `scratch` is ours and outlives the suite; nothing else touches it.
                match unsafe {
                    kernel_core::kheap::kheap_suite(base, 256 * 1024, |n, passed, name| {
                        if passed {
                            kprintln!("  [pass {:>2}] {}", n, name);
                        } else {
                            kprintln!("  [FAIL {:>2}] {}", n, name);
                        }
                    })
                } {
                    Ok(n) => kprintln!("[kheap] ALL {} HEAP INVARIANTS HOLD", n),
                    Err((idx, name)) => {
                        kprintln!("[kheap] FAILED at heap invariant {}: {}", idx, name);
                        semihosting::exit(1090 + idx as i32);
                    }
                }
            }
            // The display's own statement of its modes (ADR-191): EDID, parsed and kept for the
            // console's `display`, after the reader's contract is proved on this CPU.
            match kernel_core::edid::edid_suite(|n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            }) {
                Ok(n) => kprintln!("[edid] ALL {} EDID INVARIANTS HOLD", n),
                Err((idx, name)) => {
                    kprintln!("[edid] FAILED at edid invariant {}: {}", idx, name);
                    semihosting::exit(1080 + idx as i32);
                }
            }
            // SAFETY: the device is live and owned here; GET_DISPLAY_INFO and GET_EDID are read-only.
            let facts = unsafe { gpu.read_display_facts() };
            match (&facts.edid, facts.best) {
                (Ok(e), Some(b)) => kprintln!(
                    "[edid] {} modes, preferred {:?}, best fit {}x{} @ {}.{:02} Hz",
                    e.modes().len(),
                    e.preferred().map(|p| (p.width, p.height, p.refresh_hz())),
                    b.width,
                    b.height,
                    b.refresh_mhz / 1000,
                    (b.refresh_mhz % 1000) / 10
                ),
                (Ok(e), None) => kprintln!(
                    "[edid] {} modes, none within the driver's limits",
                    e.modes().len()
                ),
                (Err(why), _) => kprintln!("[edid] no EDID: {:?}", why),
            }
            kernel_core::edid::resident::record(facts);
            match kernel_core::virtiogpu::gpu_suite(&mut gpu, |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            }) {
                Ok(n) => {
                    kprintln!("[gpu] ALL {} VIRTIO-GPU INVARIANTS HOLD", n);
                    kprintln!(
                        "[boot] gpu suite: {} ms",
                        kernel_core::boottime::lap::<ActiveHal>("gpu")
                    );
                }
                Err((idx, name)) => {
                    kprintln!("[gpu] FAILED at gpu invariant {}: {}", idx, name);
                    semihosting::exit(301 + idx as i32);
                }
            }
            // The framebuffer console renders into REAL backing pages and hands the whole frame
            // to the display device — and proves DETACH revokes every page (REQ-GFX-002).
            match kernel_core::virtiogpu::console_suite(&mut gpu, |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            }) {
                Ok(n) => {
                    kprintln!("[fbcon] ALL {} FRAMEBUFFER-CONSOLE INVARIANTS HOLD", n);
                    kprintln!(
                        "[boot] fbcon suite: {} ms",
                        kernel_core::boottime::lap::<ActiveHal>("fbcon")
                    );
                }
                Err((idx, name)) => {
                    kprintln!("[fbcon] FAILED at fbconsole invariant {}: {}", idx, name);
                    semihosting::exit(341 + idx as i32);
                }
            }
            // The composition contract meets the scanout (ALET-P2-021, ADR-078): the model's
            // sink is now REAL backing pages and the composed frame is handed to the display
            // device itself. A quiet frame moves nothing - zero writes, zero device commands,
            // measured on the driver's own command counter.
            match kernel_core::virtiogpu::compose_suite(&mut gpu, |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            }) {
                Ok(n) => {
                    kprintln!("[compose] ALL {} REAL-PIXEL COMPOSITION INVARIANTS HOLD", n);
                    kprintln!(
                        "[boot] compose suite: {} ms",
                        kernel_core::boottime::lap::<ActiveHal>("compose")
                    );
                }
                Err((idx, name)) => {
                    kprintln!(
                        "[compose] FAILED at real-pixel composition invariant {}: {}",
                        idx,
                        name
                    );
                    semihosting::exit(640 + idx as i32);
                }
            }
            // The device the suites just qualified is the device the desktop will run on
            // (ADR-085): one bring-up, one owner, no second probe.
            desktop_gpu = Some(gpu);
        }
    }

    // Input HARDWARE (ALET-P2-021's device rung, ADR-080): the REAL devices through the input
    // session. The keyboard and pointer answer for their identity from their own config space
    // (pinned), the event path is DMA-gated, armed silence is MEASURED, and the decode->route
    // path the live desktop pumps is driven end to end with synthetic records — the same
    // shared functions, so what the suite proves is what the machine runs.
    // The terminal window's text grid (ALET-P2-021's text rung, ADR-083): arch-neutral,
    // pixel-exact, allocation-bounded - proved on every CPU, painted on the one with a desktop.
    kprintln!("");
    kprintln!("--- text-grid selftests (the terminal window's text, pixel-exact) ---");
    match kernel_core::textgrid::textgrid_suite(crate::heap::used_bytes, |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[textgrid] ALL {} TEXT-GRID INVARIANTS HOLD", n);
            kprintln!(
                "[boot] textgrid suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("textgrid")
            );
        }
        Err((idx, name)) => {
            kprintln!("[textgrid] FAILED at text-grid invariant {}: {}", idx, name);
            semihosting::exit(700 + idx as i32);
        }
    }

    // The shell personas (the GUI's convention rung): a user arrives with Windows, macOS or
    // GNOME muscle memory, and Aletheia can meet any of them without the window manager gaining
    // a second opinion about authority. The policy is pure, so every CPU proves the SAME
    // reachability contract the desktop's hit map and painter both read.
    kprintln!("");
    kprintln!(
        "--- shell-persona selftests (the desktop's conventions: reachable on every layout) ---"
    );
    match kernel_core::persona::persona_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[persona] ALL {} SHELL-PERSONA INVARIANTS HOLD", n);
            kprintln!(
                "[boot] persona suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("persona")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[persona] FAILED at shell-persona invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(700 + idx as i32);
        }
    }

    // The desktop's view of the NAMESPACE (the GUI's file rung): a bounded model with no device
    // in it, so a slow disk can never be a frozen cursor. The panel is total — defined on an
    // empty listing, on one larger than its capacity, and on a name longer than its row — and it
    // reuses its row storage, which a heap that never frees (ADR-063) requires of anything that
    // refreshes whenever the disk changes.
    kprintln!("");
    kprintln!("--- file-panel selftests (the desktop's view of the namespace: bounded, total) ---");
    match kernel_core::filepanel::filepanel_suite(&mut disk, |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[filepanel] ALL {} FILE-PANEL INVARIANTS HOLD", n);
            kprintln!(
                "[boot] filepanel suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("filepanel")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[filepanel] FAILED at file-panel invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(700 + idx as i32);
        }
    }

    // The window manager (ALET-P2-021's window rung, ADR-084): windows are a managed SET -
    // chrome the painter and the hit test agree on, a press that routes to the topmost window
    // alone, a close that ends a window's surface, queue and token together, and focus that
    // falls to a survivor or to nobody. Arch-neutral, so every CPU proves it.
    kprintln!("");
    kprintln!(
        "--- window-manager selftests (a managed set of windows: raise, drag, close, focus) ---"
    );
    match kernel_core::wm::wm_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[wm] ALL {} WINDOW-MANAGER INVARIANTS HOLD", n);
            kprintln!(
                "[boot] wm suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("wm")
            );
        }
        Err((idx, name)) => {
            kprintln!("[wm] FAILED at window-manager invariant {}: {}", idx, name);
            semihosting::exit(720 + idx as i32);
        }
    }

    // The desktop under a merciless storm (ALET-P2-021 / REQ-QUAL-007, ADR-086): thousands of
    // events against the window stack, held to what an OS must actually do at volume - closed
    // lifecycles, an honest bounded backlog, a steady state that allocates NOTHING on a heap
    // that never frees, a settled desktop that goes quiet, and the same storm twice.
    if STORMS_AT_BOOT {
        kprintln!("");
        kprintln!("--- window-storm selftests (the desktop at event volume, measured on this machine's own heap) ---");
        kernel_core::STORM_REPORT.set(|family, before, after| {
            kprintln!(
                "[{}] heap watermark across the storm: {} -> {} bytes ({} moved)",
                family,
                before,
                after,
                after.saturating_sub(before)
            )
        });
        match kernel_core::wmstorm::storm_suite(
            &mut || crate::heap::used_bytes(),
            |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            },
        ) {
            Ok(n) => {
                kprintln!("[wmstorm] ALL {} WINDOW-STORM INVARIANTS HOLD", n);
                kprintln!(
                    "[boot] wmstorm suite: {} ms",
                    kernel_core::boottime::lap::<ActiveHal>("wmstorm")
                );
            }
            Err((idx, name)) => {
                kprintln!(
                    "[wmstorm] FAILED at window-storm invariant {}: {}",
                    idx,
                    name
                );
                semihosting::exit(740 + idx as i32);
            }
        }
    }

    // The SCHEDULER under the same merciless storm (REQ-QUAL-007 / REQ-ML-002, ADR-087): strict
    // priority at volume, FIFO fairness inside a band, the advisor reordering without ever
    // changing membership, a workload lifecycle that allocates NOTHING, and the same storm twice.
    if STORMS_AT_BOOT {
        kprintln!("");
        kprintln!("--- scheduler-storm selftests (dispatch at volume, measured on this machine's own heap) ---");
        match kernel_core::schedstorm::storm_suite(
            &mut || crate::heap::used_bytes(),
            |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            },
        ) {
            Ok(n) => {
                kprintln!("[schedstorm] ALL {} SCHEDULER-STORM INVARIANTS HOLD", n);
                kprintln!(
                    "[boot] schedstorm suite: {} ms",
                    kernel_core::boottime::lap::<ActiveHal>("schedstorm")
                );
            }
            Err((idx, name)) => {
                kprintln!(
                    "[schedstorm] FAILED at scheduler-storm invariant {}: {}",
                    idx,
                    name
                );
                semihosting::exit(760 + idx as i32);
            }
        }
    }

    // The FILESYSTEM under the same merciless storm (REQ-QUAL-007 / REQ-FS-001, ADR-088): a write
    // that costs no memory, a namespace that closes, erase-on-delete at volume, a crash landing on
    // one side wherever it falls, and the same storm leaving the same device.
    if STORMS_AT_BOOT {
        kprintln!("");
        kprintln!("--- filesystem-storm selftests (the namespace at write volume, measured on this machine's own heap) ---");
        match kernel_core::fsstorm::storm_suite(
            &mut || crate::heap::used_bytes(),
            |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            },
        ) {
            Ok(n) => {
                kprintln!("[fsstorm] ALL {} FILESYSTEM-STORM INVARIANTS HOLD", n);
                kprintln!(
                    "[boot] fsstorm suite: {} ms",
                    kernel_core::boottime::lap::<ActiveHal>("fsstorm")
                );
            }
            Err((idx, name)) => {
                kprintln!(
                    "[fsstorm] FAILED at filesystem-storm invariant {}: {}",
                    idx,
                    name
                );
                semihosting::exit(780 + idx as i32);
            }
        }
    }

    // The CONSOLE under the same merciless storm (REQ-CON-001 / REQ-QUAL-007, ADR-089): a session
    // is a stream of commands, so a console that spends memory per command is a machine that dies
    // of being used.
    kprintln!("");
    kprintln!("--- line-buffer selftests (formatted output that costs no heap) ---");
    match kernel_core::linebuf::linebuf_suite(|n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => {
            kprintln!("[linebuf] ALL {} LINE-BUFFER INVARIANTS HOLD", n);
            kprintln!(
                "[boot] linebuf suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("linebuf")
            );
        }
        Err((idx, name)) => {
            kprintln!(
                "[linebuf] FAILED at line-buffer invariant {}: {}",
                idx,
                name
            );
            semihosting::exit(800 + idx as i32);
        }
    }

    if STORMS_AT_BOOT {
        kprintln!("");
        kprintln!("--- console-storm selftests (the dispatcher at command volume, on this machine's own heap) ---");
        match shellio::storm() {
            Ok(n) => {
                kprintln!("[shellstorm] ALL {} CONSOLE-STORM INVARIANTS HOLD", n);
                kprintln!(
                    "[boot] shellstorm suite: {} ms",
                    kernel_core::boottime::lap::<ActiveHal>("shellstorm")
                );
            }
            Err((idx, name)) => {
                kprintln!(
                    "[shellstorm] FAILED at console-storm invariant {}: {}",
                    idx,
                    name
                );
                semihosting::exit(820 + idx as i32);
            }
        }
    }

    kprintln!("");
    kprintln!("--- input hardware selftests (virtio-input: a real keyboard and pointer through the session) ---");
    let mut desktop_devices: Option<(virtio::Input, virtio::Input)> = None;
    match virtio::input_pair() {
        None => kprintln!("[vinput] no input device attached (skipped)"),
        Some(Err(e)) => {
            kprintln!("[vinput] device init FAILED: {:?}", e);
            semihosting::exit(679);
        }
        Some(Ok((mut kb, mut tab))) => {
            // The machine's own input facts on the boot log (the gpu display-info line's twin):
            // what the devices DECLARE, read from their config space, before anything is driven.
            kprintln!(
                "[vinput] keyboard '{}' keybits={:#x}; tablet '{}' absbits={:#x} axes {:?} {:?}",
                kb.device_name(),
                kb.ev_bits(1),
                tab.device_name(),
                tab.ev_bits(3),
                tab.abs_info(kernel_core::vinput::ABS_X),
                tab.abs_info(kernel_core::vinput::ABS_Y)
            );
            match kernel_core::vinput::vinput_suite(&mut kb, &mut tab, |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            }) {
                Ok(n) => {
                    kprintln!("[vinput] ALL {} INPUT-HARDWARE INVARIANTS HOLD", n);
                    kprintln!(
                        "[boot] vinput suite: {} ms",
                        kernel_core::boottime::lap::<ActiveHal>("vinput")
                    );
                }
                Err((idx, name)) => {
                    kprintln!(
                        "[vinput] FAILED at input-hardware invariant {}: {}",
                        idx,
                        name
                    );
                    semihosting::exit(680 + idx as i32);
                }
            }
            desktop_devices = Some((kb, tab));
        }
    }

    // The LIVE desktop (ALET-P2-021, ADR-085): the SAME desktop x86-64 runs, on this CPU's own
    // devices. Installed BEFORE the SMMUv3 gate, so its backing frames are inside the stage-2
    // identity domain enforcement covers. A machine that cannot bring it up says so and keeps
    // going on the serial console - the console is the session that matters.
    match (desktop_gpu.take(), desktop_devices.take()) {
        (Some(gpu), Some((kb, tab))) => match desktop::install(gpu, kb, tab) {
            Ok(windows) => kprintln!(
                "[desktop] LIVE: one compositor, one input session, real devices, {} managed windows (pumped from the timer PPI)",
                windows
            ),
            Err(e) => kprintln!(
                "[desktop] install refused: {} - the machine continues on the serial console",
                e
            ),
        },
        (gpu, devs) => kprintln!(
            "[desktop] not installed (graphics {}, input {}) - named, not silent",
            gpu.is_some(),
            devs.is_some()
        ),
    }
    // The interactive console (REQ-CON-001, ADR-044). Every gate above ends in a verdict and an
    // exit; this is the subsystem that lets the machine STAY up and answer a human. It is proved
    // here the same way everything else is — a scripted session against a real namespace — so the
    // gate covers the code an interactive boot runs, not a separate path that only humans see.
    kprintln!("");
    kprintln!("--- input-ring selftests (what an interrupt hands the shell) ---");
    match shellio::ring_selftest() {
        Ok(n) => {
            kprintln!("[conring] ALL {} INPUT-RING INVARIANTS HOLD", n);
            kprintln!(
                "[boot] conring suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("conring")
            );
        }
        Err((idx, name)) => {
            kprintln!("[conring] FAILED at input-ring invariant {}: {}", idx, name);
            semihosting::exit(230 + idx as i32);
        }
    }

    kprintln!("--- console selftests (line editing + command dispatch over the namespace) ---");
    match shellio::selftest() {
        Ok(n) => {
            kprintln!("[console] ALL {} CONSOLE INVARIANTS HOLD", n);
            kprintln!(
                "[boot] console suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("console")
            );
        }
        Err((idx, name)) => {
            kprintln!("[console] FAILED at console invariant {}: {}", idx, name);
            semihosting::exit(250 + idx as i32);
        }
    }

    // The SMMUv3 hardware rung (ALET-P1-018, ADR-074): discovered from the device tree,
    // programmed behind the shared contract seams, enforcement ON and proved live - LAST,
    // because what it turns on stays on until halt. Skips green, naming why, when the
    // platform declares no unit or no PCIe device rides behind it.
    kprintln!("");
    kprintln!("--- smmuv3 selftests (the IOMMU contract meets ARM silicon) ---");
    match smmu::suite(&mut |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(0) => {}
        Ok(n) => {
            kprintln!("[smmu] ALL {} SMMUV3 INVARIANTS HOLD", n);
            kprintln!(
                "[boot] smmu suite: {} ms",
                kernel_core::boottime::lap::<ActiveHal>("smmu")
            );
        }
        Err((idx, name)) => {
            kprintln!("[smmu] FAILED at smmuv3 invariant {}: {}", idx, name);
            semihosting::exit(480 + idx as i32);
        }
    }

    if STORMS_AT_BOOT {
        bench::run();
        kprintln!(
            "[boot] perf-report phase: {} ms",
            kernel_core::boottime::lap::<ActiveHal>("perf-report")
        );
    }

    kprintln!("");
    // The heap every suite left behind, so a gate log shows the margin the console and the
    // desktop start with (ADR-154).
    if !STORMS_AT_BOOT {
        kprintln!(
            "[boot] deferred in this interactive image (ADR-163): bench, soak, mlrisk-stress, wmstorm, schedstorm, fsstorm, shellstorm - the gate image proves them on every push"
        );
    }
    let suites = kernel_core::boottime::summary::<ActiveHal>();
    kprintln!(
        "[boot] suites: {} timed, {} ms total, slowest {} at {} ms",
        suites.laps,
        suites.total_ms,
        suites.slowest,
        suites.slowest_ms
    );
    kprintln!(
        "[boot] heap: {} B used, {} B free after every suite",
        heap::used_bytes(),
        heap::free_bytes()
    );
    kprintln!(
        "[e2e] PASS — boot + spine + {} invariants + capability-lifetime + memory-management + virtual-memory + user-mode + filesystem + console + benchmark complete",
        13
    );

    // Built with `--features interactive`, the boot does NOT end here: it hands the machine to
    // whoever is at the serial line. The gate builds without the feature, so its exit-code contract
    // is untouched (a session has no verdict to give).
    #[cfg(feature = "interactive")]
    shellio::interactive();

    #[cfg(not(feature = "interactive"))]
    semihosting::exit(0);
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    kprintln!("[KERNEL PANIC] {}", info);
    semihosting::exit(101);
}

/// The live storm (ADR-082): take frames from this machine's OWN allocator under a storm owner
/// until the meter is under the watermark, then let the reclaimer take them back through the real
/// ownership table. The free count must come back EXACTLY to where it started.
fn reclaim_storm() -> kernel_core::reclaim::StormReport {
    use kernel_core::frameown::Owner;
    use kernel_core::mlsched::MemoryMeter;
    use kernel_core::reclaim::{Candidate, ReclaimOps, Reclaimer, StormReport};
    struct RealOps;
    impl ReclaimOps for RealOps {
        fn evict(&mut self, _task: kernel_core::sched::TaskId, owner: Owner) -> u64 {
            // Return every frame the owner holds through the ownership table - the primitive
            // address-space teardown uses (ADR-032) - walked frame by frame so the count is the
            // TABLE's, not the storm's memory of itself.
            let base = frames::base();
            let total = frames::total_count();
            let mut freed = 0u64;
            for i in 0..total {
                let pa = base + i * kernel_core::vmaddr::PAGE_SIZE;
                if frames::owner_of(pa) == Some(owner) && frames::free_addr_as(pa, owner) {
                    freed += 1;
                }
            }
            freed
        }
    }
    let owner = Owner::address_space(199).expect("the storm owner tag is in range");
    let total = frames::total_count() as u64;
    let free_before = frames::free_count() as u64;
    let meter = |free: u64| MemoryMeter {
        total_pages: total,
        free_pages: free,
    };
    let mut taken = 0u64;
    while !meter(frames::free_count() as u64).under_pressure() {
        match frames::alloc_as(owner) {
            Some(_) => taken += 1,
            None => break,
        }
    }
    let free_at_pressure = frames::free_count() as u64;
    // The resident advisor sees the pressure too: its ledger counts the crossing (ADR-081).
    let _ = kernel_core::mlsched::resident::observe_memory(meter(free_at_pressure));
    let mut r = Reclaimer::load(kernel_core::reclaim::BUNDLED_RECLAIM_MODEL);
    let storm = Candidate {
        task: kernel_core::sched::TaskId(0x5701),
        owner,
        footprint_pages: taken,
        priority: kernel_core::priosched::Priority(11),
        submitted_secs: 0,
        protected: false,
        features: [0; kernel_core::mlrisk_contract::N_FEATURES],
    };
    let frames_reclaimed = match r.reclaim(meter(free_at_pressure), &[storm], &mut RealOps) {
        Ok(out) => out.frames_reclaimed,
        Err(_) => 0,
    };
    let free_after = frames::free_count() as u64;
    let _ = kernel_core::mlsched::resident::observe_memory(meter(free_after));
    StormReport {
        free_before,
        total,
        taken,
        free_at_pressure,
        frames_reclaimed,
        free_after,
    }
}
