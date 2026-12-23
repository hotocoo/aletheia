//! Aletheia kernel core — the arch-independent contracts every bare-metal kernel target shares.
//!
//! Aletheia is its OWN operating system. This crate holds what is identical across CPU targets and
//! carries NO architecture, IO, or OS-import baggage:
//!
//! * the `Hal` trait (ADR-019) — the hardware primitives each backend provides;
//! * the capability-secure [`spine`] — the content-addressed store, unforgeable capability engine,
//!   intent→action pipeline, and secure IPC — a pure `no_std`+`alloc` reification of the M1 System
//!   Core with NO architecture dependency; and
//! * the [`selftest`] invariant suite — the M1 acceptance criteria as an arch-independent function
//!   that reports each check through a caller-supplied logger (so the core owns the invariant logic
//!   and its naming, while each target owns only the console presentation).
//!
//! Each target crate (`kernel/` aarch64, `kernel-x86_64/`, `kernel-riscv64/`) depends on this crate
//! and provides its OWN backend `impl Hal` plus its own console — so the trait, the spine, and the
//! invariant suite are each defined exactly once instead of being `#[path]`-copied per target
//! (gap-register Issue 1: core kernel abstractions are not duplicated across architecture crates).
//! It imports no Linux/macOS/Darwin/POSIX; the CPU architecture is a hardware target, Rust is the
//! implementation language. Because the spine is arch-independent, its invariants are also proved on
//! the host in this crate's own `cargo test` (`tests/invariants.rs`) — fast, no QEMU required —
//! complementing the per-target QEMU VM gates (Issue 1 acceptance: arch-independent invariants run
//! in hosted tests).
#![no_std]

extern crate alloc;

pub mod ahci;
pub mod anomaly;
pub mod appliance;
pub mod appwin;
pub mod arpcache;
pub mod bcache;
pub mod bench;
pub mod bootroot;
pub mod boottime;
pub mod browser;
pub mod capalg;
pub mod capstore;
pub mod capvault;
pub mod clock;
pub mod compositor;
pub mod compress;
pub mod conring;
pub mod content;
pub mod crew;
pub mod crypto;
pub mod deadva;
pub mod desktop;
pub mod device;
pub mod devirq;
pub mod dhcp;
pub mod dma;
pub mod dns;
pub mod e1000;
pub mod ed25519;
pub mod edid;
pub mod elf;
pub mod entropy;
pub mod faultclass;
pub mod faultdev;
pub mod fbcon;
pub mod filepanel;
pub mod fixmath;
pub mod font8x8;
pub mod framealloc;
pub mod frameown;
pub mod fs;
pub mod fsstorm;
pub mod fwcfg;
pub mod gang;
pub mod ggmlquant;
mod ggmltables;
pub mod gguf;
pub mod grant;
pub mod hda;
pub mod hkdf;
pub mod hpet;
pub mod http;
pub mod infer;
pub mod infersuite;
pub mod iommu;
pub mod ipc;
pub mod jobs;
pub mod keymap;
pub mod kheap;
pub mod layout;
pub mod lethe;
pub mod lethe_contract;
pub mod lethed;
pub mod linebuf;
pub mod login;
pub mod memattr;
pub mod mlrisk;
pub mod mlrisk_contract;
pub mod mlrisk_stress;
pub mod mlsched;
pub mod netguard;
pub mod nvme;
pub mod persist;
pub mod persona;
pub mod pm;
pub mod policy;
pub mod priosched;
pub mod progout;
pub mod progsock;
pub mod ptreclaim;
pub mod reclaim;
pub mod reentry;
pub mod sched;
pub mod schedstorm;
pub mod selftest;
pub mod settings;
pub mod sha512;
pub mod shell;
pub mod shellstorm;
pub mod shootdown;
pub mod smmu;
pub mod smpsched;
pub mod soak;
pub mod spine;
pub mod storage;
pub mod supervisor;
pub mod sync;
pub mod syscall;
pub mod taskfeat;
pub mod tcp;
pub mod tcpconn;
pub mod tcpnet;
pub mod tcpsuite;
pub mod teardown;
pub mod textgrid;
pub mod tlsclient;
pub mod tlshandshake;
pub mod tlsrecord;
pub mod trust;
pub mod udpv4;
pub mod usermem;
pub mod vinput;
pub mod virtioblk;
pub mod virtiogpu;
pub mod virtionet;
pub mod virtiopci;
pub mod virtq;
pub mod vmaddr;
pub mod vtd;
pub mod wm;
pub mod wmstorm;
pub mod x25519;
pub mod x509;
pub mod xhci;

/// The storm's own measurement channel: the caller installs a reporter so the boot log can carry
/// the two numbers behind the allocation claim (ADR-086). Absent, the claim is still enforced —
/// it is only quieter.
pub static STORM_REPORT: spin_report::Slot = spin_report::Slot::new();

/// A one-slot function pointer with no lock: written once at boot before any suite runs.
pub mod spin_report {
    use core::sync::atomic::{AtomicUsize, Ordering};

    pub struct Slot(AtomicUsize);

    impl Default for Slot {
        fn default() -> Self {
            Slot::new()
        }
    }

    impl Slot {
        pub const fn new() -> Self {
            Slot(AtomicUsize::new(0))
        }
        /// Install the reporter. Called once, before the suites run. The family tag is passed
        /// through so one reporter can serve every storm and each line names ITS suite.
        pub fn set(&self, f: fn(&'static str, usize, usize)) {
            self.0.store(f as usize, Ordering::Relaxed);
        }
        pub(crate) fn call(&self, family: &'static str, a: usize, b: usize) {
            let p = self.0.load(Ordering::Relaxed);
            if p != 0 {
                // SAFETY: the slot only ever holds a `fn(&'static str, usize, usize)` stored by
                // `set`.
                let f: fn(&'static str, usize, usize) = unsafe { core::mem::transmute(p) };
                f(family, a, b);
            }
        }
    }
}

/// Report one storm's heap measurement, tagged with the family that measured it.
pub(crate) fn storm_report(family: &'static str, before: usize, after: usize) {
    STORM_REPORT.call(family, before, after);
}

/// The arch-independent hardware primitives the Aletheia kernel needs from a target backend. Every
/// target implements this for its own `…Hal` struct; the kernel is written against the trait, never
/// against a specific CPU. Associated functions (no `self`) so the active backend is statically
/// selected and zero-cost.
/// `ticks` of a `hz` counter in nanoseconds, the conversion every [`Hal::ticks_to_ns`] uses. The
/// product is taken in 128 bits: in 64 a 100 MHz counter overflows `ticks * 10^9` after 184 s, and
/// a saturating product then FREEZES the clock there, so every wait bounded by it never ends
/// (x86-64's HPET under QEMU, and its TSC on VirtualBox after a few seconds). A zero frequency is
/// read as a counter already in nanoseconds.
pub fn ticks_to_ns_at(ticks: u64, hz: u64) -> u64 {
    if hz == 0 {
        return ticks;
    }
    (ticks as u128 * 1_000_000_000 / hz as u128) as u64
}

pub trait Hal {
    /// Human-readable name of the active target backend.
    fn arch_name() -> &'static str;
    /// Monotonic hardware tick counter (for latency measurement).
    fn timer_ticks() -> u64;
    /// Tick frequency in Hz.
    fn timer_freq_hz() -> u64;
    /// Convert ticks to nanoseconds using the backend's own frequency.
    fn ticks_to_ns(ticks: u64) -> u64;
    /// Current CPU privilege level, as a small integer (backend-defined meaning).
    fn current_privilege() -> u64;
    /// Halt the machine with an exit status (VM/firmware-defined). Diverges.
    fn exit(code: i32) -> !;
}
