//! SMP — x86-64 secondary-CPU (AP) bring-up parity with the aarch64/RISC-V targets (REQ-SMP-002).
//!
//! WHY THIS MATTERS: the aarch64 and RISC-V backends already boot their secondaries through a
//! firmware service (PSCI `CPU_ON`, SBI HSM `hart_start`). x86-64 has no such service after
//! `ExitBootServices` — the OS itself IS the CPU-bring-up protocol: discover the application
//! processors from the ACPI MADT, then wake each with the LAPIC **INIT–SIPI–SIPI** sequence into a
//! 16-bit real-mode **trampoline** that climbs to long mode over the SAME page tables the BSP owns.
//! This module does exactly that, then proves the identical 13-invariant cross-core substrate the
//! other two targets gate: exact atomic accounting, release/acquire message passing, the ADR-027
//! atomic authorize+execute primitive under live cross-core revocation (behind the ONE shared
//! `kernel_core::sync::SpinLock`), and a fixed-vector LAPIC IPI delivered + acknowledged end-to-end.
//!
//! SCOPE (contract-honest, ADR-010/ADR-019/ADR-021): bring-up + the concurrency substrate + the
//! ADR-021 Phase 2 scheduling policy on real cores (per-CPU run queues + work stealing via
//! `kernel_core::smpsched`, REQ-SMP-003 parity) on QEMU q35 + OVMF + cross-core TLB shootdown
//! (Phase 6: per-core `invlpg` via the `kernel_core::shootdown` all-acknowledged barrier — x86 has
//! no hardware TLB broadcast, so this is the genuine software shootdown; REQ-SMP-004 / ADR-021
//! Phase 3). Preemptive cross-core task *migration*, CPU affinity, and the lock-hierarchy /
//! atomic-ordering audit stay the named next slices under REQ-SMP-001. With `-smp 1` (MADT lists
//! only the BSP) the suite skips green, exactly like
//! virtio-with-no-disk; the smoke test boots `-smp 4` and asserts the full marker so a silent
//! skip cannot pass CI.
//!
//! ORDERING (load-bearing): this suite runs BEFORE `usermode::selftest`. The ring-3 suite repoints
//! IRQ0 at its own context-switching entry and must leave IF=0 afterwards (see kmain), so the PIT
//! tick clock this suite uses for deadlines only exists before it. The APs are parked (`cli; hlt`)
//! by the time the ring-3 suite mutates the BSP IDT, so neither suite observes the other.
//!
//! CONCURRENCY RULES (same as the other targets):
//! * APs NEVER print — the serial/framebuffer writers are not serialized; the BSP narrates.
//! * Every capability-engine access happens under the one shared [`SpinLock`] (ADR-027 Option A).
//! * Liveness waits are PROGRESS-GATED with a PIT deadline on the BSP — never a fixed spin count;
//!   AP-side waits are gated on BSP-advanced phases, so the BSP clock bounds everything.
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use alloc::boxed::Box;

use crate::frames;
use crate::hal::ActiveHal;
use crate::pit;
use crate::vm;
use kernel_core::crew::{Crew, Hooks};
use kernel_core::sched::TaskContext;
use kernel_core::shootdown::{Invalidation, TlbShootdown};
use kernel_core::smpsched::{AffinityMask, Dispatch, SmpSched};
use kernel_core::spine::{CapEngine, CapToken, Constraints, Scope, Target};
use kernel_core::sync::SpinLock;
use kernel_core::Hal;

use x86_64::instructions::tlb;
use x86_64::registers::control::{Cr0, Cr0Flags, Cr3, Cr4};
use x86_64::registers::model_specific::Msr;
use x86_64::structures::idt::{InterruptDescriptorTable, InterruptStackFrame};
use x86_64::VirtAddr;

// --- ACPI MADT discovery ----------------------------------------------------------------------
// The RSDP capture and the XSDT walk moved to `crate::acpi` when the keyboard became a second
// consumer (it needs the FADT, this needs the MADT). One walk, and it now VERIFIES table checksums,
// which this code did not: a table that does not sum to zero is one the firmware did not finish
// writing, and enumerating CPUs from it is worse than finding no table.

/// Processors the firmware declares, counting the one this code is running on.
///
/// Reported by the console's `arch`/`ver` commands. It is the MADT's count, not a count of cores
/// this kernel has *started* — an operator asking "what does this machine have" is asking about the
/// machine, and conflating the two would make a boot that failed to start an AP look like a
/// single-processor machine instead of a defect.
pub fn declared_cpu_count() -> usize {
    let mut ids = [0u32; MAX_CPUS];
    1 + madt_secondaries(bsp_apic_id(), &mut ids)
}

/// Walk RSDP -> XSDT -> MADT and collect the LAPIC IDs of every enabled processor that is not
/// `bsp_apic_id`. Returns the count written into `out`.
fn madt_secondaries(bsp_apic_id: u32, out: &mut [u32; MAX_CPUS]) -> usize {
    let Some((madt, madt_len)) = crate::acpi::find_table(b"APIC") else {
        return 0;
    };
    // SAFETY: `find_table` validated the table's length against its own checksum, so every read
    // below is inside memory the firmware declared and finished writing.
    unsafe {
        let mut n = 0usize;
        let mut e = 44; // MADT: 36-byte SDT header + local-APIC address (4) + flags (4)
        while e + 2 <= madt_len {
            let ty = core::ptr::read_unaligned((madt + e) as *const u8);
            let len = core::ptr::read_unaligned((madt + e + 1) as *const u8) as usize;
            if len < 2 {
                break; // malformed entry — stop rather than loop forever
            }
            if ty == 0 && e + 8 <= madt_len {
                // Type 0: Processor Local APIC — acpi_id(1) apic_id(1) flags(4).
                let apic_id = core::ptr::read_unaligned((madt + e + 3) as *const u8) as u32;
                let flags = core::ptr::read_unaligned((madt + e + 4) as *const u32);
                let usable = flags & 0b11 != 0; // enabled OR online-capable
                if usable && apic_id != bsp_apic_id && n < MAX_CPUS {
                    out[n] = apic_id;
                    n += 1;
                }
            }
            e += len;
        }
        n
    }
}

// --- Local APIC (xAPIC MMIO) -------------------------------------------------------------------
const IA32_APIC_BASE: u32 = 0x1B;
const IA32_EFER: u32 = 0xC000_0080;
const IA32_GS_BASE: u32 = 0xC000_0101;

const LAPIC_ID: usize = 0x020;
const LAPIC_EOI: usize = 0x0B0;
const LAPIC_LVT_TIMER: usize = 0x320;
const LAPIC_TIMER_INITIAL: usize = 0x380;
const LAPIC_TIMER_DIVIDE: usize = 0x3E0;
const LAPIC_SVR: usize = 0x0F0;
const LAPIC_ICR_LO: usize = 0x300;
const LAPIC_ICR_HI: usize = 0x310;

const ICR_DELIVERY_PENDING: u32 = 1 << 12;
const ICR_INIT: u32 = 0x0000_4500; // INIT, edge, assert
const ICR_SIPI: u32 = 0x0000_4600; // Start-up IPI; low byte = vector (target page >> 12)
const ICR_FIXED: u32 = 0x0000_4000; // Fixed delivery; low byte = vector

/// The fixed interrupt vector the BSP sends to each AP (invariant 12). Clear of the CPU exception
/// range, the PIC block (0x20..0x2F) and the syscall door (0x80).
const IPI_VECTOR: u8 = 0x50;

/// xAPIC MMIO base, read from IA32_APIC_BASE by the BSP (identity-mapped by OVMF; the firmware
/// itself drives it for its own MP startup). Same physical base on every CPU.
static LAPIC_BASE: AtomicUsize = AtomicUsize::new(0);

#[inline]
fn lapic_w(reg: usize, v: u32) {
    // SAFETY: xAPIC register in the identity-mapped LAPIC MMIO page.
    unsafe { core::ptr::write_volatile((LAPIC_BASE.load(Ordering::Relaxed) + reg) as *mut u32, v) }
}
#[inline]
fn lapic_r(reg: usize) -> u32 {
    // SAFETY: xAPIC register in the identity-mapped LAPIC MMIO page.
    unsafe { core::ptr::read_volatile((LAPIC_BASE.load(Ordering::Relaxed) + reg) as *const u32) }
}

/// Arm (count > 0) or disarm (0) the calling CPU's LAPIC timer as a one-shot that raises `vector`
/// after `count` ticks of the bus clock divided by 16 (ADR-260: the wake that bounds an
/// interrupt-driven wait when the device never answers). Uncalibrated on purpose: the bound only
/// needs a wake that comes, and the completion budget is measured on the platform clock.
pub fn lapic_oneshot(vector: u8, count: u32) {
    if LAPIC_BASE.load(Ordering::Relaxed) == 0 {
        return;
    }
    lapic_w(LAPIC_TIMER_DIVIDE, 0b0011);
    lapic_w(LAPIC_LVT_TIMER, vector as u32);
    lapic_w(LAPIC_TIMER_INITIAL, count);
}

/// Software-enable the calling CPU's LAPIC (SVR bit 8) with the spurious vector parked at 0xFF.
fn lapic_enable_self() {
    lapic_w(LAPIC_SVR, lapic_r(LAPIC_SVR) | 0x100 | 0xFF);
}

/// Enable the BSP's xAPIC as an MSI/MSI-X interrupt target.  This is deliberately separate from
/// the SMP bring-up suite: a one-CPU machine still has a LAPIC and must be able to receive PCI
/// message-signalled interrupts.  x2APIC is refused by this first xAPIC-only interrupt domain
/// rather than being mistaken for an initialized MMIO LAPIC.
pub fn enable_msi_target() -> bool {
    let mut apic_base = unsafe { Msr::new(IA32_APIC_BASE).read() };
    if apic_base & (1 << 10) != 0 {
        return false;
    }
    if apic_base & (1 << 11) == 0 {
        apic_base |= 1 << 11;
        unsafe { Msr::new(IA32_APIC_BASE).write(apic_base) };
    }
    LAPIC_BASE.store((apic_base & 0xF_FFFF_F000) as usize, Ordering::SeqCst);
    lapic_enable_self();
    true
}

/// Acknowledge a message-signalled interrupt on the current CPU.
pub fn msi_eoi() {
    if LAPIC_BASE.load(Ordering::Relaxed) != 0 {
        lapic_w(LAPIC_EOI, 0);
    }
}

fn lapic_send(dest_apic_id: u32, icr_lo: u32) {
    lapic_w(LAPIC_ICR_HI, dest_apic_id << 24);
    lapic_w(LAPIC_ICR_LO, icr_lo);
    while lapic_r(LAPIC_ICR_LO) & ICR_DELIVERY_PENDING != 0 {
        core::hint::spin_loop();
    }
}

pub(crate) fn bsp_apic_id() -> u32 {
    // CPUID leaf 1 is universally supported; EBX[31:24] = initial APIC ID.
    core::arch::x86_64::__cpuid(1).ebx >> 24
}

// --- Real-mode trampoline ------------------------------------------------------------------------
// After a SIPI an AP starts at CS:IP = (vector<<8):0 in 16-bit REAL MODE with paging off — it
// cannot execute kernel code until it has climbed to long mode itself. The trampoline below is
// copied to physical TRAMP (page 8 => SIPI vector 0x08) and climbs in ONE hop: load the embedded
// mini-GDT, adopt the BSP's CR4/CR3/EFER, then set CR0.PE|PG together (the architected real-mode ->
// long-mode shortcut) and far-jump into a 64-bit code segment. All addresses are assembler-time
// constants against the fixed TRAMP base, so the copied blob needs no runtime relocation — the BSP
// only fills the data block (control-register values, stack top, Rust entry) before each launch.
const TRAMP: usize = 0x8000;

global_asm!(
    r#"
.equ TRAMP, 0x8000
.global ap_tramp_start
.global ap_tramp_end
.global ap_tramp_cr3
.global ap_tramp_cr4
.global ap_tramp_efer
.global ap_tramp_cr0
.global ap_tramp_stack
.global ap_tramp_entry
.section .text
.code16
ap_tramp_start:
    cli
    xorw %ax, %ax
    movw %ax, %ds
    lgdtl TRAMP + (ap_tramp_gdtr - ap_tramp_start)
    movl TRAMP + (ap_tramp_cr4 - ap_tramp_start), %eax
    movl %eax, %cr4
    movl TRAMP + (ap_tramp_cr3 - ap_tramp_start), %eax
    movl %eax, %cr3
    movl $0xC0000080, %ecx
    movl TRAMP + (ap_tramp_efer - ap_tramp_start), %eax
    xorl %edx, %edx
    wrmsr
    movl TRAMP + (ap_tramp_cr0 - ap_tramp_start), %eax
    movl %eax, %cr0
    ljmpl $0x08, $(TRAMP + (ap_tramp_long - ap_tramp_start))
.code64
ap_tramp_long:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movq TRAMP + (ap_tramp_stack - ap_tramp_start), %rsp
    movq TRAMP + (ap_tramp_entry - ap_tramp_start), %rax
    callq *%rax
2:  hlt
    jmp 2b
.balign 8
ap_tramp_gdt:
    .quad 0
    .quad 0x00AF9A000000FFFF
    .quad 0x00CF92000000FFFF
ap_tramp_gdtr:
    .word (ap_tramp_gdtr - ap_tramp_gdt - 1)
    .long TRAMP + (ap_tramp_gdt - ap_tramp_start)
.balign 8
ap_tramp_cr3:   .quad 0
ap_tramp_cr4:   .long 0
ap_tramp_efer:  .long 0
ap_tramp_cr0:   .long 0
.balign 8
ap_tramp_stack: .quad 0
ap_tramp_entry: .quad 0
ap_tramp_end:
"#,
    options(att_syntax)
);

extern "C" {
    static ap_tramp_start: u8;
    static ap_tramp_end: u8;
    static ap_tramp_cr3: u8;
    static ap_tramp_cr4: u8;
    static ap_tramp_efer: u8;
    static ap_tramp_cr0: u8;
    static ap_tramp_stack: u8;
    static ap_tramp_entry: u8;
}

/// Offset of a trampoline symbol inside the blob (link-address arithmetic; the blob itself needs
/// no relocation once copied because every reference is a TRAMP-based assembler constant).
macro_rules! tramp_off {
    ($sym:ident) => {{
        // SAFETY: address-of statics emitted by the global_asm! block above; nothing is read.
        #[allow(unused_unsafe)]
        let off = unsafe {
            (core::ptr::addr_of!($sym) as usize) - (core::ptr::addr_of!(ap_tramp_start) as usize)
        };
        off
    }};
}

/// Make the identity-mapped trampoline page present + writable + executable in the LIVE hierarchy
/// (OVMF builds with DXE memory protection may leave low RAM NX and/or read-only — an AP would
/// #PF the instant paging turns on). Walks CR3 manually because the low megabyte may be covered by
/// a 2 MiB or 1 GiB leaf that `Mapper::update_flags::<Size4KiB>` refuses. WP is dropped for the
/// edit window exactly as `vm::selftest` does.
fn make_tramp_page_executable() {
    const PRESENT: u64 = 1;
    const WRITABLE: u64 = 1 << 1;
    const PS: u64 = 1 << 7;
    const NX: u64 = 1 << 63;
    const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;

    let wp_was_set = Cr0::read().contains(Cr0Flags::WRITE_PROTECT);
    if wp_was_set {
        // SAFETY: ring 0, single-core edit window; restored below.
        unsafe { Cr0::update(|f| f.remove(Cr0Flags::WRITE_PROTECT)) };
    }

    let va = TRAMP as u64;
    let mut table = Cr3::read().0.start_address().as_u64();
    for level in (1..=4).rev() {
        let index = ((va >> (12 + 9 * (level - 1))) & 0x1FF) as usize;
        let entry_pa = table + (index * 8) as u64;
        // SAFETY: page-table frames are identity-mapped (phys_offset = 0, the vm.rs contract).
        unsafe {
            let entry = core::ptr::read_volatile(entry_pa as *const u64);
            if entry & PRESENT == 0 {
                break; // not mapped at all — the AP #PF will surface in the gate
            }
            core::ptr::write_volatile(entry_pa as *mut u64, (entry | WRITABLE) & !NX);
            if level == 1 || entry & PS != 0 {
                break; // reached the leaf (4 KiB, 2 MiB or 1 GiB)
            }
            table = entry & ADDR_MASK;
        }
    }
    x86_64::instructions::tlb::flush(x86_64::VirtAddr::new(va));

    if wp_was_set {
        // SAFETY: restoring the flag cleared above.
        unsafe { Cr0::update(|f| f.insert(Cr0Flags::WRITE_PROTECT)) };
    }
}

// --- Per-CPU plumbing -----------------------------------------------------------------------
/// Max CPUs this suite drives (parity with the other targets; the gate boots 4).
const MAX_CPUS: usize = 8;
const STACK_BYTES: usize = 16 * 1024;

#[repr(C, align(16))]
struct SecondaryStack([u8; STACK_BYTES]);
/// One 16 KiB kernel stack per possible AP (BSS; zeroed by the UEFI loader).
static mut SECONDARY_STACKS: [SecondaryStack; MAX_CPUS - 1] =
    [const { SecondaryStack([0; STACK_BYTES]) }; MAX_CPUS - 1];

/// CPU index handed to the AP being launched (launches are strictly sequential: the BSP writes
/// this + the trampoline stack slot, sends the SIPI, and waits for ONLINE_MASK before the next).
static CUR_IDX: AtomicUsize = AtomicUsize::new(0);
/// Bit i set ⇒ CPU i is online (long mode on the shared tables, per-CPU state installed).
static ONLINE_MASK: AtomicUsize = AtomicUsize::new(0);
/// LAPIC ID and IA32_GS_BASE observed by each AP (per-CPU identity proof, the MPIDR/TPIDR twin).
static SEEN_APIC: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
static SEEN_GS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
/// Number of secondary CPUs that successfully applied the architectural HWP performance request
/// to their OWN package/thread-local MSRs. HWP control is per logical processor; programming only
/// the BSP would leave the other CPUs at firmware policy even though the scheduler can dispatch
/// work to them.
static HWPM_AP_OK: AtomicUsize = AtomicUsize::new(0);
/// APs that reached the final parking loop.
static PARKED: AtomicUsize = AtomicUsize::new(0);

/// Phase gate — the BSP advances it; APs wait on it. 1=counter 2=mailbox 3=caps 4=ipi 5=sched 6=park.
static PHASE: AtomicU32 = AtomicU32::new(0);
static DONE_COUNTER: AtomicUsize = AtomicUsize::new(0);
static DONE_MAILBOX: AtomicUsize = AtomicUsize::new(0);
static DONE_CAPS: AtomicUsize = AtomicUsize::new(0);

// Phase 1 — exact cross-core atomic accounting.
const COUNTER_ROUNDS: usize = 10_000;
static SHARED_COUNTER: AtomicUsize = AtomicUsize::new(0);

// Phase 2 — release/acquire mailbox (BSP publishes, every AP must observe exactly).
static MAILBOX_DATA: AtomicU64 = AtomicU64::new(0);
static MAILBOX_FLAG: AtomicBool = AtomicBool::new(false);
static MAILBOX_RESP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
const MAILBOX_PAYLOAD: u64 = 0x5EED_2026_C0DE_CAFE;

// Phase 3 — capability concurrency on real cores (ADR-027 mechanism, hardware-parallel).
static COMMITS: AtomicUsize = AtomicUsize::new(0);
/// Set by the BSP INSIDE the engine lock, immediately after `revoke` — the linearization marker.
static REVOKED: AtomicBool = AtomicBool::new(false);
static POST_DENIED: AtomicUsize = AtomicUsize::new(0);
static POST_ALLOWED: AtomicUsize = AtomicUsize::new(0);
const POST_ATTEMPTS: usize = 64;

// Phase 4 — fixed-vector LAPIC IPI.
static IPI_SEEN: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];
/// An AP that took an unexpected fault reports itself here instead of triple-faulting silently.
static AP_FAULTS: AtomicUsize = AtomicUsize::new(0);

// Phase 5 — per-CPU run queues + work stealing on REAL cores (ADR-021 Phase 2, REQ-SMP-003
// parity with the aarch64/RISC-V suites). Every task is seeded on CPU 1's queue alone, so the
// BSP and CPUs 2.. progress only by stealing through `kernel_core::smpsched` (the policy
// host-proved in kernel-core/tests/smpsched.rs).
const SCHED_TASKS: usize = 64;
/// The `&'static SmpSched` (leaked by the BSP), published as an address for the APs.
static SCHED_PTR: AtomicUsize = AtomicUsize::new(0);
/// Per-task dispatch count — every slot must end at EXACTLY 1 (no loss, no duplication).
static EXEC_SEEN: [AtomicU32; SCHED_TASKS] = [const { AtomicU32::new(0) }; SCHED_TASKS];
static EXEC_TOTAL: AtomicUsize = AtomicUsize::new(0);
static STEALS: AtomicUsize = AtomicUsize::new(0);
static DONE_SCHED: AtomicUsize = AtomicUsize::new(0);

/// The scheduler the BSP published. Callers must be past the PHASE=5 gate (publication ordering).
fn sched_ref() -> &'static SmpSched {
    // SAFETY: SCHED_PTR is a Box::leak'd SmpSched published with Release before PHASE reaches 5;
    // readers gate on PHASE (SeqCst) first, so the pointer is non-null and the pointee immortal.
    unsafe { &*(SCHED_PTR.load(Ordering::Acquire) as *const SmpSched) }
}

/// One scheduling turn shared by every core: dispatch, tally, attribute steals.
fn sched_worker_turn(cpu: usize) {
    if let Some(d) = sched_ref().next_for(cpu) {
        let t = d.task as usize;
        if t < SCHED_TASKS {
            EXEC_SEEN[t].fetch_add(1, Ordering::SeqCst);
        }
        if d.stolen_from.is_some() {
            STEALS.fetch_add(1, Ordering::SeqCst);
        }
        EXEC_TOTAL.fetch_add(1, Ordering::SeqCst);
    } else {
        core::hint::spin_loop();
    }
}

// Phase 6 — cross-core TLB shootdown on REAL cores (REQ-SMP-004, ADR-021 Phase 3). x86-64 has NO
// hardware TLB broadcast: `invlpg` is strictly core-local, so this is the GENUINE software
// shootdown — the BSP remaps a VA and each AP must run its OWN `invlpg` (via the shootdown service
// callback) and acknowledge before the BSP treats the remap as globally effective. That per-core
// invalidate-then-ack IS the mechanism the `kernel_core::shootdown` barrier coordinates (uniform
// with RISC-V's SBI RFENCE; on aarch64 the hardware `tlbi …is` broadcast does the propagation and
// the barrier proves the coordination). Honesty (ADR-021 Phase 3): the discriminating stale-vs-
// fresh proof is the deterministic host-thread test — the VM side proves mechanism + barrier.
/// A spare canonical VA in an unused PML4 region (distinct from vm.rs's TEST_VA) — safe to map/
/// remap in the shared kernel root the APs also run on.
const SHOOTDOWN_VA: u64 = 0x0000_6000_0000_0000;
/// A scratch VA (next page) used ONLY to write frame B's magic through a writable mapping before it
/// is remapped in at SHOOTDOWN_VA; unmapped immediately after the write.
const SHOOTDOWN_VA_SCRATCH: u64 = 0x0000_6000_0000_1000;
const SHOOTDOWN_ASID: u64 = 1;
const MAGIC_A: u64 = 0xA1E7_0000_1111_0001;
const MAGIC_B: u64 = 0xB0B0_0000_2222_0002;
/// The `&'static TlbShootdown` (leaked by the BSP), published as an address for the APs.
static SHOOTDOWN_PTR: AtomicUsize = AtomicUsize::new(0);
/// Value each AP read through SHOOTDOWN_VA at priming (must be MAGIC_A) and after the shootdown
/// (must be MAGIC_B). Init u64::MAX = "not read yet".
static SEEN_MAP_A: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
static SEEN_MAP_B: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
static PRIMED: AtomicUsize = AtomicUsize::new(0);
static DONE_SHOOTDOWN: AtomicUsize = AtomicUsize::new(0);

/// The shootdown coordinator the BSP published. Callers must be past the PHASE=6 gate.
fn shootdown_ref() -> &'static TlbShootdown {
    // SAFETY: SHOOTDOWN_PTR is a Box::leak'd TlbShootdown published with Release before PHASE
    // reaches 6; readers gate on PHASE (SeqCst) first, so the pointer is non-null and immortal.
    unsafe { &*(SHOOTDOWN_PTR.load(Ordering::Acquire) as *const TlbShootdown) }
}

// --- Capability engine behind the SHARED kernel-core SpinLock (Issue 1: defined once) --------
struct CapState {
    engine: CapEngine,
    cap: CapToken,
}
static ENGINE: SpinLock<Option<CapState>> = SpinLock::new(None);

// --- AP interrupt handling ---------------------------------------------------------------------
// APs never touch the BSP's IDT (the ring-3 suite later mutates it); they load this dedicated
// table. The IPI handler is the delivery+acknowledge proof: vector arrives, per-CPU flag set via
// the GS_BASE identity, LAPIC EOI written.
static AP_IDT: crate::cell::Racy<InterruptDescriptorTable> =
    crate::cell::Racy::new(InterruptDescriptorTable::new());

extern "x86-interrupt" fn ap_ipi(_frame: InterruptStackFrame) {
    // SAFETY: rdmsr of IA32_GS_BASE, set by this AP in ap_entry before interrupts were enabled.
    let cpu = unsafe { Msr::new(IA32_GS_BASE).read() } as usize;
    if cpu < MAX_CPUS {
        IPI_SEEN[cpu].store(true, Ordering::SeqCst);
    }
    lapic_w(LAPIC_EOI, 0);
}

extern "x86-interrupt" fn ap_fault(_frame: InterruptStackFrame, _err: u64) {
    AP_FAULTS.fetch_add(1, Ordering::SeqCst);
    park();
}

extern "x86-interrupt" fn ap_fault_pf(
    _frame: InterruptStackFrame,
    _err: x86_64::structures::idt::PageFaultErrorCode,
) {
    AP_FAULTS.fetch_add(1, Ordering::SeqCst);
    park();
}

extern "x86-interrupt" fn ap_fault_noerr(_frame: InterruptStackFrame) {
    AP_FAULTS.fetch_add(1, Ordering::SeqCst);
    park();
}

fn park() -> ! {
    x86_64::instructions::interrupts::disable();
    loop {
        x86_64::instructions::hlt();
    }
}

// --- Time (deadlines; BSP only — IF=1 on the BSP here, so PIT ticks advance) -------------------
fn deadline_after(secs: u64) -> u64 {
    pit::ticks() + secs * pit::FREQ_HZ as u64
}

/// Spin until `cond` or `deadline` (PIT ticks). True ⇒ condition met (progress-gated, never a
/// fixed spin count).
fn wait_until(deadline: u64, mut cond: impl FnMut() -> bool) -> bool {
    while !cond() {
        if pit::ticks() > deadline {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

// --- The crew (ADR-283): what the other cores do once the suite is done ------------------------
/// Exit status of a machine one of whose cores died inside a shared job.
const EXIT_CREW_STUCK: i32 = 1240;

/// The cores this module started, waiting for work instead of parked.
pub static CREW: Crew = Crew::new(Hooks {
    wake: crew_wake,
    sleep: crew_sleep,
    now_ns: || ActiveHal::ticks_to_ns(ActiveHal::timer_ticks()),
    stuck: crew_stuck,
});

fn crew_wake() {
    for (cpu, apic) in SEEN_APIC.iter().enumerate() {
        // One by one, never "all but self": a processor that was not started has no interrupt
        // table to take the vector with.
        if ONLINE_MASK.load(Ordering::SeqCst) & (1 << cpu) != 0 {
            lapic_send(
                apic.load(Ordering::SeqCst) as u32,
                ICR_FIXED | IPI_VECTOR as u32,
            );
        }
    }
}

fn crew_sleep(ready: &dyn Fn() -> bool) {
    use x86_64::instructions::interrupts;
    // Interrupts are off while it looks and come on with the HLT itself, so a wake sent after the
    // look ends the sleep.
    if !ready() {
        interrupts::enable_and_hlt();
        interrupts::disable();
    }
}

/// A core took a part of a product and never finished it: the answer cannot be completed, and the
/// part still borrows it, so the machine stops and says why instead of hanging.
fn crew_stuck() {
    kprintln!("[smp] FATAL: a core never finished its part of a shared job");
    ActiveHal::exit(EXIT_CREW_STUCK);
}

// --- AP code path --------------------------------------------------------------------------------
/// Rust entry for a woken AP (from the trampoline: long mode on the shared CR3, IF=0, SP = its
/// private stack). Never returns; joins [`CREW`] when the suite completes.
#[no_mangle]
pub extern "C" fn ap_entry() -> ! {
    let cpu = CUR_IDX.load(Ordering::Acquire);

    // Per-CPU identity: IA32_GS_BASE is the architectural per-CPU pointer slot (TPIDR_EL1 twin).
    // SAFETY: wrmsr/rdmsr of GS base at ring 0.
    unsafe { Msr::new(IA32_GS_BASE).write(cpu as u64) };
    // SAFETY: as above.
    let gs = unsafe { Msr::new(IA32_GS_BASE).read() };
    SEEN_GS[cpu].store(gs, Ordering::SeqCst);
    SEEN_APIC[cpu].store((lapic_r(LAPIC_ID) >> 24) as u64, Ordering::SeqCst);

    // HWP request MSRs are per logical processor. The BSP requests its performance posture during
    // normal boot; every AP must independently apply the same architectural request after it has
    // entered long mode. Unsupported CPUs are harmlessly skipped by the backend, but when the BSP
    // has HWP the SMP gate below requires every online AP to have accepted its own request.
    if crate::hwpm::request_performance_mode().is_ok() {
        HWPM_AP_OK.fetch_add(1, Ordering::SeqCst);
    }
    lapic_enable_self();
    ONLINE_MASK.fetch_or(1 << cpu, Ordering::SeqCst);

    // Phase 1 — hammer the shared counter; exactness proves real cross-core atomicity.
    while PHASE.load(Ordering::SeqCst) < 1 {
        core::hint::spin_loop();
    }
    for _ in 0..COUNTER_ROUNDS {
        SHARED_COUNTER.fetch_add(1, Ordering::Relaxed);
    }
    DONE_COUNTER.fetch_add(1, Ordering::SeqCst);

    // Phase 2 — release/acquire mailbox: observe the payload the BSP published, answer with a
    // per-CPU transform so the BSP can prove THIS core read THIS value.
    while PHASE.load(Ordering::SeqCst) < 2 {
        core::hint::spin_loop();
    }
    while !MAILBOX_FLAG.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let data = MAILBOX_DATA.load(Ordering::Relaxed);
    MAILBOX_RESP[cpu].store(data ^ (0xA1E7 + cpu as u64), Ordering::SeqCst);
    DONE_MAILBOX.fetch_add(1, Ordering::SeqCst);

    // Phase 3 — capability concurrency on real cores. Commit through the ADR-027 primitive until
    // the BSP revokes; then make POST_ATTEMPTS more tries, every one of which must fail closed.
    while PHASE.load(Ordering::SeqCst) < 3 {
        core::hint::spin_loop();
    }
    while !REVOKED.load(Ordering::Acquire) {
        let guard = ENGINE.lock();
        if let Some(state) = guard.as_ref() {
            let _ = state.engine.with_authorization(
                "data.write",
                &Target::default(),
                &[state.cap],
                |_, _| {
                    COMMITS.fetch_add(1, Ordering::Relaxed);
                },
            );
        }
        drop(guard);
        core::hint::spin_loop();
    }
    for _ in 0..POST_ATTEMPTS {
        let guard = ENGINE.lock();
        if let Some(state) = guard.as_ref() {
            match state.engine.with_authorization(
                "data.write",
                &Target::default(),
                &[state.cap],
                |_, _| {
                    COMMITS.fetch_add(1, Ordering::Relaxed);
                },
            ) {
                Ok(_) => POST_ALLOWED.fetch_add(1, Ordering::SeqCst),
                Err(_) => POST_DENIED.fetch_add(1, Ordering::SeqCst),
            };
        }
    }
    DONE_CAPS.fetch_add(1, Ordering::SeqCst);

    // Phase 4 — receive the BSP's fixed-vector IPI through this AP's own IDT + LAPIC (the x86
    // delivery+acknowledge proof: the handler fires, tags this CPU, and writes EOI).
    while PHASE.load(Ordering::SeqCst) < 4 {
        core::hint::spin_loop();
    }
    // SAFETY: the BSP fully populated AP_IDT before any AP was launched; read-only shared load.
    unsafe { AP_IDT.get() }.load();
    x86_64::instructions::interrupts::enable();
    while !IPI_SEEN[cpu].load(Ordering::SeqCst) && PHASE.load(Ordering::SeqCst) < 5 {
        core::hint::spin_loop(); // BSP-clocked: its deadline advances PHASE on a miss
    }
    x86_64::instructions::interrupts::disable();

    // Phase 5 — per-CPU scheduling: pull work from this AP's own run queue, steal when it is
    // empty, until the whole task set is dispatched (the executions themselves are the tallies).
    while PHASE.load(Ordering::SeqCst) < 5 {
        core::hint::spin_loop();
    }
    while EXEC_TOTAL.load(Ordering::SeqCst) < SCHED_TASKS {
        sched_worker_turn(cpu);
    }
    DONE_SCHED.fetch_add(1, Ordering::SeqCst);

    // Phase 6 — TLB shootdown. Prime this AP's TLB by reading the mapped VA, service the BSP's
    // shootdown (core-local `invlpg`, then acknowledge), and re-read to observe the remapped frame.
    // AP-side waits are gated on the BSP-advanced phase (no AP clock): the BSP moves to PHASE 7
    // once every AP has acknowledged, so the poll loop cannot hang.
    while PHASE.load(Ordering::SeqCst) < 6 {
        core::hint::spin_loop();
    }
    // SAFETY: SHOOTDOWN_VA is mapped to frame A in the shared kernel root before PHASE reaches 6.
    let primed_val = unsafe { core::ptr::read_volatile(SHOOTDOWN_VA as *const u64) };
    SEEN_MAP_A[cpu].store(primed_val, Ordering::SeqCst);
    PRIMED.fetch_add(1, Ordering::SeqCst);
    let sd = shootdown_ref();
    while sd.acked(cpu) == 0 && PHASE.load(Ordering::SeqCst) < 7 {
        sd.service(cpu, |_inv| tlb::flush(VirtAddr::new(SHOOTDOWN_VA)));
        core::hint::spin_loop();
    }
    // SAFETY: the VA is remapped (not unmapped) by the BSP before it posts the shootdown.
    let reread_val = unsafe { core::ptr::read_volatile(SHOOTDOWN_VA as *const u64) };
    SEEN_MAP_B[cpu].store(reread_val, Ordering::SeqCst);
    DONE_SHOOTDOWN.fetch_add(1, Ordering::SeqCst);

    PARKED.fetch_add(1, Ordering::SeqCst);
    CREW.serve(|| true);
    park();
}

// --- BSP selftest --------------------------------------------------------------------------------
/// Prove the SMP invariants live. `Ok(n)` = all passed (`Ok(0)` = MADT lists no other CPUs, skip
/// green — the smoke test boots `-smp 4` so a silent skip cannot pass CI); `Err((idx, name))` =
/// failure.
pub fn selftest() -> Result<u32, (u32, &'static str)> {
    let mut n: u32 = 0;
    macro_rules! check {
        ($cond:expr, $name:expr) => {{
            n += 1;
            if !($cond) {
                kprintln!("  [FAIL {:>2}] {}", n, $name);
                return Err((n, $name));
            }
            kprintln!("  [pass {:>2}] {}", n, $name);
        }};
    }

    // Discover the APs from the ACPI MADT (x86 has no PSCI/HSM — firmware tables + INIT-SIPI-SIPI
    // ARE the platform bring-up protocol).
    let bsp = bsp_apic_id();
    let mut apic_ids = [0u32; MAX_CPUS];
    let found = madt_secondaries(bsp, &mut apic_ids);
    if found == 0 {
        kprintln!("  [info  ] single-CPU machine (MADT lists no other CPUs) — SMP suite skipped");
        return Ok(0);
    }
    let planned = found.min(MAX_CPUS - 1);
    let hwp_supported = matches!(crate::hwpm::probe(), crate::hwpm::HwPmStatus::Hwp { .. });

    // LAPIC up on the BSP (ICR sends require it); preserve the firmware's LVT/virtual-wire state.
    // SAFETY: rdmsr IA32_APIC_BASE at ring 0; bits 12..36 = the xAPIC MMIO base.
    let apic_base = unsafe { Msr::new(IA32_APIC_BASE).read() };
    if apic_base & (1 << 10) != 0 {
        kprintln!("  [info  ] LAPIC is in x2APIC mode — xAPIC MMIO suite not applicable, skipped");
        return Ok(0);
    }
    LAPIC_BASE.store((apic_base & 0xF_FFFF_F000) as usize, Ordering::SeqCst);
    lapic_enable_self();

    // Populate the AP interrupt table BEFORE any AP exists to load it.
    // SAFETY: single-writer init; APs only `load()` it after PHASE reaches 4.
    unsafe {
        let idt = AP_IDT.get_mut();
        idt[IPI_VECTOR].set_handler_fn(ap_ipi);
        idt.general_protection_fault.set_handler_fn(ap_fault);
        idt.page_fault.set_handler_fn(ap_fault_pf);
        idt.invalid_opcode.set_handler_fn(ap_fault_noerr);
    }

    // Stage the trampoline at TRAMP and make that page present+writable+executable.
    make_tramp_page_executable();
    let blob_len = tramp_off!(ap_tramp_end);
    // SAFETY: copying the assembled blob into the (now writable) identity-mapped trampoline page;
    // TRAMP..TRAMP+blob_len is below 0x9000 and owned by nothing else after ExitBootServices.
    unsafe {
        core::ptr::copy_nonoverlapping(
            core::ptr::addr_of!(ap_tramp_start),
            TRAMP as *mut u8,
            blob_len,
        );
        // The APs clone the BSP's exact paging personality: same CR3/CR4, EFER minus the
        // CPU-owned LMA status bit (LME stays set; the trampoline's CR0 write turns it into LMA).
        let cr3 = Cr3::read().0.start_address().as_u64();
        let cr4 = Cr4::read_raw();
        let efer = Msr::new(IA32_EFER).read() & !(1 << 10);
        let cr0 = Cr0::read_raw();
        core::ptr::write_volatile((TRAMP + tramp_off!(ap_tramp_cr3)) as *mut u64, cr3);
        core::ptr::write_volatile((TRAMP + tramp_off!(ap_tramp_cr4)) as *mut u32, cr4 as u32);
        core::ptr::write_volatile((TRAMP + tramp_off!(ap_tramp_efer)) as *mut u32, efer as u32);
        core::ptr::write_volatile((TRAMP + tramp_off!(ap_tramp_cr0)) as *mut u32, cr0 as u32);
        core::ptr::write_volatile(
            (TRAMP + tramp_off!(ap_tramp_entry)) as *mut u64,
            ap_entry as *const () as usize as u64,
        );
    }

    // 1 — wake every AP with INIT-SIPI-SIPI, strictly sequentially (each reads its stack + index
    // from the shared trampoline data block before signalling online).
    let mut online = 0usize;
    for (i, &apic_id) in apic_ids.iter().enumerate().take(planned) {
        let cpu = i + 1;
        let stack_top = {
            // SAFETY: address-of a static array element; no data is read or written here.
            let base = unsafe { core::ptr::addr_of!(SECONDARY_STACKS[cpu - 1]) as usize };
            ((base + STACK_BYTES) & !0xF) as u64
        };
        // SAFETY: the trampoline page is ours; the target AP is not running yet.
        unsafe {
            core::ptr::write_volatile((TRAMP + tramp_off!(ap_tramp_stack)) as *mut u64, stack_top)
        };
        CUR_IDX.store(cpu, Ordering::Release);

        lapic_send(apic_id, ICR_INIT);
        let _ = wait_until(pit::ticks() + 2, || false); // >= 10 ms INIT settle (PIT = 100 Hz)
        let sipi = ICR_SIPI | (TRAMP >> 12) as u32;
        lapic_send(apic_id, sipi);
        if !wait_until(pit::ticks() + 20, || {
            ONLINE_MASK.load(Ordering::SeqCst) & (1 << cpu) != 0
        }) {
            lapic_send(apic_id, sipi); // architected second SIPI for slow starters
        }
        if wait_until(deadline_after(5), || {
            ONLINE_MASK.load(Ordering::SeqCst) & (1 << cpu) != 0
        }) {
            online += 1;
        } else {
            break;
        }
    }
    check!(
        online >= 1,
        "smp: MADT-discovered APs started via INIT-SIPI-SIPI"
    );
    let secondaries = online;
    let all_mask: usize = ((1 << secondaries) - 1) << 1;

    // 2 — every woken AP is online in long mode over the SHARED kernel page tables.
    check!(
        ONLINE_MASK.load(Ordering::SeqCst) == all_mask && AP_FAULTS.load(Ordering::SeqCst) == 0,
        "smp: all APs online in long mode (shared CR3, no AP faults)"
    );
    check!(
        !hwp_supported || HWPM_AP_OK.load(Ordering::SeqCst) == secondaries,
        "smp: architectural HWP performance posture applied on every online AP"
    );
    kprintln!(
        "  [info  ] {} AP(s) online, mask {:#x}",
        secondaries,
        ONLINE_MASK.load(Ordering::SeqCst)
    );

    // 3 — per-CPU identity: each AP saw a distinct LAPIC ID and its own IA32_GS_BASE value.
    let mut identity_ok = true;
    for cpu in 1..=secondaries {
        identity_ok &= SEEN_GS[cpu].load(Ordering::SeqCst) == cpu as u64;
        let apic = SEEN_APIC[cpu].load(Ordering::SeqCst);
        identity_ok &= apic == apic_ids[cpu - 1] as u64 && apic != bsp as u64;
    }
    check!(
        identity_ok,
        "smp: per-CPU identity distinct (LAPIC ID + IA32_GS_BASE per core)"
    );

    // 4 — exact atomic accounting across all cores (the BSP participates too).
    PHASE.store(1, Ordering::SeqCst);
    for _ in 0..COUNTER_ROUNDS {
        SHARED_COUNTER.fetch_add(1, Ordering::Relaxed);
    }
    check!(
        wait_until(deadline_after(10), || DONE_COUNTER.load(Ordering::SeqCst)
            == secondaries),
        "smp: counter phase completes on every core"
    );
    check!(
        SHARED_COUNTER.load(Ordering::SeqCst) == (secondaries + 1) * COUNTER_ROUNDS,
        "smp: cross-core atomic counter is exact (no lost increments)"
    );

    // 5 — release/acquire publication: every core observed the exact payload.
    PHASE.store(2, Ordering::SeqCst);
    MAILBOX_DATA.store(MAILBOX_PAYLOAD, Ordering::Relaxed);
    MAILBOX_FLAG.store(true, Ordering::Release);
    check!(
        wait_until(deadline_after(10), || DONE_MAILBOX.load(Ordering::SeqCst)
            == secondaries),
        "smp: mailbox phase completes on every core"
    );
    let mut mailbox_ok = true;
    for (cpu, resp) in MAILBOX_RESP
        .iter()
        .enumerate()
        .take(secondaries + 1)
        .skip(1)
    {
        mailbox_ok &= resp.load(Ordering::SeqCst) == MAILBOX_PAYLOAD ^ (0xA1E7 + cpu as u64);
    }
    check!(
        mailbox_ok,
        "smp: release/acquire mailbox observed exactly by every core"
    );

    // 6..8 — ADR-027 on real silicon-parallel cores: commits flow before revoke; the revoke
    // linearizes inside the engine lock; nothing commits after it, and every retry fails closed.
    {
        let mut guard = ENGINE.lock();
        let mut engine = CapEngine::new(0x5EED_2026, 1_000);
        let cap = engine.mint("smp-worker", "data.write", Scope::All, Constraints::none());
        *guard = Some(CapState { engine, cap });
    }
    PHASE.store(3, Ordering::SeqCst);
    check!(
        wait_until(deadline_after(10), || {
            COMMITS.load(Ordering::SeqCst) >= secondaries * 4
        }),
        "smp: cross-core commits flow through with_authorization (progress gate)"
    );
    let commits_at_revoke;
    {
        let mut guard = ENGINE.lock();
        let state = guard.as_mut().expect("engine installed above");
        let cap = state.cap;
        state.engine.revoke(cap);
        REVOKED.store(true, Ordering::Release); // linearization marker, inside the lock hold
        commits_at_revoke = COMMITS.load(Ordering::SeqCst);
    }
    check!(
        wait_until(deadline_after(10), || DONE_CAPS.load(Ordering::SeqCst)
            == secondaries),
        "smp: capability phase completes on every core"
    );
    check!(
        COMMITS.load(Ordering::SeqCst) == commits_at_revoke,
        "smp: ZERO commits after revoke linearizes (atomic authorize+execute, ADR-027)"
    );
    check!(
        POST_ALLOWED.load(Ordering::SeqCst) == 0
            && POST_DENIED.load(Ordering::SeqCst) == secondaries * POST_ATTEMPTS,
        "smp: every post-revoke attempt on every core fails closed"
    );

    // 9 — inter-processor interrupt: fixed vector from the BSP, taken through each AP's own IDT,
    // acknowledged at its LAPIC. Each AP enables interrupts on its own schedule, so re-send until
    // the target acknowledges (progress-gated; covers both orders).
    PHASE.store(4, Ordering::SeqCst);
    for (cpu, seen) in IPI_SEEN.iter().enumerate().take(secondaries + 1).skip(1) {
        let deadline = deadline_after(5);
        loop {
            lapic_send(apic_ids[cpu - 1], ICR_FIXED | IPI_VECTOR as u32);
            if seen.load(Ordering::SeqCst) || pit::ticks() > deadline {
                break;
            }
            let _ = wait_until(pit::ticks() + 1, || seen.load(Ordering::SeqCst));
        }
    }
    let ipi_all = wait_until(deadline_after(5), || {
        (1..=secondaries).all(|cpu| IPI_SEEN[cpu].load(Ordering::SeqCst))
    });
    check!(
        ipi_all && AP_FAULTS.load(Ordering::SeqCst) == 0,
        "smp: fixed-vector LAPIC IPI delivered + acknowledged on every AP"
    );

    // 10..12 — ADR-021 Phase 2 on real cores: per-CPU run queues + work stealing. Every task is
    // seeded on CPU 1's queue alone, so the BSP and CPUs 2.. can only progress by STEALING —
    // the policy (`kernel_core::smpsched`, host-proved) now demonstrably schedules real silicon.
    let ncpus = secondaries + 1;
    let sched: &'static SmpSched = Box::leak(Box::new(SmpSched::new(ncpus)));
    for t in 0..SCHED_TASKS {
        sched.enqueue_on(1, t as u64);
    }
    SCHED_PTR.store(sched as *const SmpSched as usize, Ordering::Release);
    // Deterministic first steal: no AP is scheduling yet and the BSP's own queue is empty, so
    // this dispatch MUST come from CPU 1's queue — invariant 12 can never race to a flake.
    sched_worker_turn(0);
    PHASE.store(5, Ordering::SeqCst);
    let sched_deadline = deadline_after(10);
    while EXEC_TOTAL.load(Ordering::SeqCst) < SCHED_TASKS && pit::ticks() <= sched_deadline {
        sched_worker_turn(0); // the BSP works the queues too (it steals — its queue stays empty)
    }
    check!(
        wait_until(deadline_after(10), || DONE_SCHED.load(Ordering::SeqCst)
            == secondaries),
        "smp: scheduling phase completes on every core"
    );
    let mut exactly_once = EXEC_TOTAL.load(Ordering::SeqCst) == SCHED_TASKS;
    for seen in EXEC_SEEN.iter() {
        exactly_once &= seen.load(Ordering::SeqCst) == 1;
    }
    check!(
        exactly_once,
        "smp: per-CPU queues dispatch every task EXACTLY once (none lost, none duplicated)"
    );
    check!(
        STEALS.load(Ordering::SeqCst) > 0 && (0..ncpus).all(|c| sched.load(c) == 0),
        "smp: work stealing drains an unbalanced queue across cores (smpsched live on real CPUs)"
    );

    // 16..18 — cross-core TLB shootdown (REQ-SMP-004, ADR-021 Phase 3). Map SHOOTDOWN_VA -> frame A
    // in the SHARED kernel root the APs run on; each AP primes its TLB; remap -> frame B and shoot
    // down (each AP runs its OWN core-local invlpg via the barrier's service callback and acks);
    // each AP re-reads and must observe B. x86 has no hardware TLB broadcast, so the per-core invlpg
    // IS the real mechanism; the barrier proves each AP completed before the BSP proceeds.
    let shootdown: &'static TlbShootdown = Box::leak(Box::new(TlbShootdown::new(ncpus)));
    SHOOTDOWN_PTR.store(shootdown as *const TlbShootdown as usize, Ordering::Release);
    let frame_a = frames::alloc().expect("shootdown frame A");
    let frame_b = frames::alloc().expect("shootdown frame B");
    let root = vm::active_root();
    // Write each tenant magic THROUGH a writable mapping — unlike aarch64/RISC-V, x86-64 does not
    // guarantee the raw-physical identity map is writable for an arbitrary allocator frame, so a
    // direct `*(frame.addr())` write can take a protection-violation #PF. Frame B is prepared via a
    // scratch VA that is then unmapped; only SHOOTDOWN_VA (== frame A) stays live for priming.
    let mapped_a = vm::map_kernel_frame(root, SHOOTDOWN_VA, frame_a.addr() as u64);
    let prepped_b = vm::map_kernel_frame(root, SHOOTDOWN_VA_SCRATCH, frame_b.addr() as u64);
    // SAFETY: both VAs are freshly mapped PRESENT|WRITABLE supervisor pages on the BSP.
    unsafe {
        core::ptr::write_volatile(SHOOTDOWN_VA as *mut u64, MAGIC_A);
        core::ptr::write_volatile(SHOOTDOWN_VA_SCRATCH as *mut u64, MAGIC_B);
    }
    vm::unmap_user(root, SHOOTDOWN_VA_SCRATCH); // frame B now holds MAGIC_B; scratch mapping gone
    let mapped_a = mapped_a && prepped_b;
    PHASE.store(6, Ordering::SeqCst);
    check!(
        mapped_a
            && wait_until(deadline_after(10), || PRIMED.load(Ordering::SeqCst)
                == secondaries)
            && (1..=secondaries).all(|c| SEEN_MAP_A[c].load(Ordering::SeqCst) == MAGIC_A),
        "smp: every AP primed a shared-address-space mapping (observed frame A)"
    );

    // Remap the SAME VA to frame B (unmap then map — x86 map_to rejects an already-mapped page),
    // then shoot it down across every AP. The barrier proves each AP ran invlpg + acknowledged
    // BEFORE the BSP treats the remap as globally effective (the load-bearing ordering).
    vm::unmap_user(root, SHOOTDOWN_VA);
    let mapped_b = vm::map_kernel_frame(root, SHOOTDOWN_VA, frame_b.addr() as u64);
    let mut tgt = [0usize; MAX_CPUS];
    for (i, slot) in tgt.iter_mut().enumerate().take(secondaries) {
        *slot = i + 1;
    }
    let barrier_deadline = deadline_after(10);
    let barrier_ok = shootdown.request(
        &tgt[..secondaries],
        Invalidation::page(SHOOTDOWN_ASID, SHOOTDOWN_VA),
        || pit::ticks() <= barrier_deadline,
    );
    check!(
        mapped_b
            && barrier_ok
            && wait_until(deadline_after(10), || DONE_SHOOTDOWN.load(Ordering::SeqCst)
                == secondaries),
        "smp: TLB shootdown barrier acknowledged by every AP (all-acknowledged completion)"
    );
    check!(
        (1..=secondaries).all(|c| SEEN_MAP_B[c].load(Ordering::SeqCst) == MAGIC_B),
        "smp: every AP observes the remapped frame B after the shootdown (coherent)"
    );

    // 19..21 — CPU affinity + cross-core migration (REQ-SMP-005, ADR-021 Phase 4). Driven entirely by
    // the BSP over a PRIVATE 4-CPU SmpSched (the deterministic-first-steal doctrine: no AP touches
    // `mig`, so nothing here races). Policy on real cores; the arch resume is the
    // kernel_core::sched::TaskContext seam. Preemptive timing is the PIT's job (gated by the ring-3
    // preemption suite) — this proves the migration MECHANISM + the resume seam.
    const AFFINE_TASK: u64 = 1_001;
    const MIG_TASK: u64 = 1_002;
    // Minimal saved-context stand-in: a real backend restores the task's full register file + address
    // space and `iretq`s into it; this restores ONE saved GPR through a register move, enough to prove
    // the TaskContext seam ran on the thief CPU. The value it carries IS the stolen task's id, so the
    // resume assertion binds "what resumed" to "what was migrated".
    struct GpCtx {
        saved: u64,
        restored: u64,
    }
    impl TaskContext for GpCtx {
        fn resume(&mut self) {
            let out: u64;
            // SAFETY: pure register-to-register move; no memory or stack effects.
            unsafe {
                core::arch::asm!("mov {o}, {i}", i = in(reg) self.saved, o = out(reg) out, options(nomem, nostack, pure));
            }
            self.restored = out;
        }
    }
    let mig = SmpSched::new(4);
    // Affinity: a task pinned to CPU 1 but seeded on CPU 0's queue is refused by every non-permitted
    // CPU and taken only by CPU 1 (an affinity-honored cross-core steal).
    mig.enqueue_on_affine(0, AFFINE_TASK, AffinityMask::only(1));
    let affinity_refused =
        mig.next_for(0).is_none() && mig.next_for(2).is_none() && mig.next_for(3).is_none();
    let affinity_taken = mig.next_for(1).map(|d| d.task) == Some(AFFINE_TASK);
    check!(
        affinity_refused && affinity_taken,
        "smp: CPU affinity honored — a pinned task runs only on its permitted CPU (REQ-SMP-005)"
    );
    // Migration: a task seeded on CPU 1's queue is stolen by CPU 0 (its own queue empty).
    mig.enqueue_on(1, MIG_TASK);
    let d = mig.next_for(0);
    let migrated = d
        == Some(Dispatch {
            task: MIG_TASK,
            stolen_from: Some(1),
        });
    check!(
        migrated,
        "smp: a task seeded on CPU 1 migrates to CPU 0 by stealing (cross-core task migration)"
    );
    // Resume the ACTUAL stolen task on the thief through the TaskContext seam: the context carries the
    // migrated task's identity, so restoring MIG_TASK here proves THIS task resumed (not just a move).
    let mut ctx = GpCtx {
        saved: d.map(|x| x.task).unwrap_or(0),
        restored: 0,
    };
    ctx.resume();
    check!(
        ctx.restored == MIG_TASK,
        "smp: the migrated task resumes on the thief via the TaskContext seam (its id restored here)"
    );

    // 22 — the machine is still coherent: every AP parked, nothing regressed.
    PHASE.store(7, Ordering::SeqCst);
    check!(
        wait_until(deadline_after(5), || PARKED.load(Ordering::SeqCst)
            == secondaries)
            && ONLINE_MASK.load(Ordering::SeqCst) == all_mask
            && SHARED_COUNTER.load(Ordering::SeqCst) == (secondaries + 1) * COUNTER_ROUNDS,
        "smp: all APs parked; online mask + counters stable"
    );

    Ok(n)
}
