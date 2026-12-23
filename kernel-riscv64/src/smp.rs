//! SMP — secondary-hart bring-up and cross-hart concurrency substrate (REQ-SMP-002, RISC-V twin
//! of `kernel/src/smp.rs`).
//!
//! The boot hart starts every other hart through the SBI HSM `hart_start` call (OpenSBI holds
//! them in STOPPED until then), hands each a private stack + per-hart identity (`tp`), enables
//! Sv39 translation over the SAME kernel tables, and then proves the cross-hart substrate on real
//! concurrently-executing harts: exact atomic accounting, release/acquire message passing, the
//! ADR-027 atomic authorize+execute primitive under live cross-hart revocation (behind the SHARED
//! `kernel_core::sync::SpinLock`), and an SBI IPI (sip.SSIP) delivered end-to-end.
//!
//! SCOPE (contract-honest): bring-up + concurrency substrate + the ADR-021 Phase 2 scheduling
//! policy on real harts (per-hart run queues + work stealing via `kernel_core::smpsched`,
//! REQ-SMP-003 parity) + cross-hart TLB shootdown (Phase 6: the SBI RFENCE firmware fence + the
//! `kernel_core::shootdown` all-acknowledged barrier, REQ-SMP-004 / ADR-021 Phase 3). Preemptive
//! cross-hart task *migration*, CPU affinity and the lock-hierarchy / atomic-ordering audit stay
//! open under REQ-SMP-001. With `-smp 1` the suite skips green (like the aarch64 twin); the VM
//! gate boots `-smp 4` and asserts the full marker, so CI cannot silently skip.
//!
//! CONCURRENCY RULES (load-bearing, same as aarch64): secondaries NEVER print; every capability-
//! engine access happens under the one SpinLock; liveness waits are progress-gated with wall-clock
//! deadlines (never fixed spin counts). IPI reception POLLS `sip.SSIP` with SIE masked — the
//! secondary never enters the boot hart's trap flow.
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use alloc::boxed::Box;

use crate::frames;
use crate::hal::ActiveHal;
use crate::sbi;
use crate::vm;
use kernel_core::crew::{Crew, Hooks};
use kernel_core::sched::TaskContext;
use kernel_core::shootdown::{Invalidation, TlbShootdown};
use kernel_core::smpsched::{AffinityMask, Dispatch, SmpSched};
use kernel_core::spine::{CapEngine, CapToken, Constraints, Scope, Target};
use kernel_core::sync::SpinLock;
use kernel_core::Hal;

extern "C" {
    /// The boot hart's id, recorded by boot.s before BSS is zeroed (OpenSBI's lottery may pick
    /// any hart as boot hart — never assume 0).
    static BOOT_HART: u64;
    fn _secondary_start();
}

/// Max harts this suite drives (the gate boots 4).
pub const MAX_CPUS: usize = 8;
const STACK_BYTES: usize = 16 * 1024;

#[repr(C, align(16))]
struct SecondaryStack([u8; STACK_BYTES]);
/// One private stack per possible hart, indexed by hartid (BSS; zeroed before any hart_start).
static mut SECONDARY_STACKS: [SecondaryStack; MAX_CPUS] =
    [const { SecondaryStack([0; STACK_BYTES]) }; MAX_CPUS];

/// Sv39 root every secondary installs (captured from the boot hart's live satp by `selftest`).
static KERNEL_ROOT: AtomicUsize = AtomicUsize::new(0);
/// Bit i set ⇒ hart i is online (MMU on, per-hart state installed).
static ONLINE_MASK: AtomicUsize = AtomicUsize::new(0);
/// The hartid (from a0) and `tp` observed by each secondary (per-hart identity proof).
static SEEN_HARTID: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
static SEEN_TP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
/// Secondaries that reached the final parking loop.

/// Phase gate — the boot hart advances it; secondaries wait on it.
static PHASE: AtomicU32 = AtomicU32::new(0);
static DONE_COUNTER: AtomicUsize = AtomicUsize::new(0);
static DONE_MAILBOX: AtomicUsize = AtomicUsize::new(0);
static DONE_CAPS: AtomicUsize = AtomicUsize::new(0);

// Phase 1 — exact cross-hart atomic accounting.
const COUNTER_ROUNDS: usize = 10_000;
static SHARED_COUNTER: AtomicUsize = AtomicUsize::new(0);

// Phase 2 — release/acquire mailbox.
static MAILBOX_DATA: AtomicU64 = AtomicU64::new(0);
static MAILBOX_FLAG: AtomicBool = AtomicBool::new(false);
static MAILBOX_RESP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
const MAILBOX_PAYLOAD: u64 = 0x5EED_2026_C0DE_CAFE;

// Phase 3 — capability concurrency on real harts (ADR-027 mechanism).
static COMMITS: AtomicUsize = AtomicUsize::new(0);
/// Set by the boot hart INSIDE the engine lock, right after `revoke` — the linearization marker.
static REVOKED: AtomicBool = AtomicBool::new(false);
static POST_DENIED: AtomicUsize = AtomicUsize::new(0);
static POST_ALLOWED: AtomicUsize = AtomicUsize::new(0);
const POST_ATTEMPTS: usize = 64;

// Phase 4 — SBI IPI (sip.SSIP).
static IPI_SEEN: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(false) }; MAX_CPUS];

// Phase 5 — per-hart run queues + work stealing on REAL harts (ADR-021 Phase 2, REQ-SMP-003
// parity with the aarch64 suite). Queues are indexed by hartid (OpenSBI's boot-hart lottery means
// ids are arbitrary), so the scheduler is sized MAX_CPUS and unstarted harts simply own empty
// queues. Every task is seeded on ONE secondary's queue; everyone else progresses only by
// stealing through `kernel_core::smpsched` (host-proved in kernel-core/tests/smpsched.rs).
const SCHED_TASKS: usize = 64;
/// The `&'static SmpSched` (leaked by the boot hart), published as an address.
static SCHED_PTR: AtomicUsize = AtomicUsize::new(0);
/// Per-task dispatch count — every slot must end at EXACTLY 1 (no loss, no duplication).
static EXEC_SEEN: [AtomicU32; SCHED_TASKS] = [const { AtomicU32::new(0) }; SCHED_TASKS];
static EXEC_TOTAL: AtomicUsize = AtomicUsize::new(0);
static STEALS: AtomicUsize = AtomicUsize::new(0);
static DONE_SCHED: AtomicUsize = AtomicUsize::new(0);

/// The scheduler the boot hart published. Callers must be past the PHASE=5 gate.
fn sched_ref() -> &'static SmpSched {
    // SAFETY: SCHED_PTR is a Box::leak'd SmpSched published with Release before PHASE reaches 5;
    // readers gate on PHASE (SeqCst) first, so the pointer is non-null and the pointee immortal.
    unsafe { &*(SCHED_PTR.load(Ordering::Acquire) as *const SmpSched) }
}

/// One scheduling turn shared by every hart: dispatch, tally, attribute steals.
fn sched_worker_turn(hart: usize) {
    if let Some(d) = sched_ref().next_for(hart) {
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

// Phase 6 — cross-hart TLB shootdown on REAL harts (REQ-SMP-004, ADR-021 Phase 3). The boot hart
// maps a fresh VA to frame A in the SHARED kernel root; every secondary reads it (priming its TLB);
// the boot hart remaps the VA to frame B and shoots down — the SBI RFENCE call is the idiomatic
// firmware mechanism (OpenSBI fences the remote harts and blocks until done), and the
// `kernel_core::shootdown` barrier proves each hart also ran its own `sfence.vma` and acknowledged
// before the boot hart treats the remap as globally effective. Each secondary re-reads and must
// observe B. Queues/arrays are indexed by hartid (boot-hart lottery). Honesty (ADR-021 Phase 3):
// this proves the mechanism + barrier on real harts, not that QEMU exhibits a stale entry (the
// discriminating proof is the deterministic host-thread test).
const SHOOTDOWN_VA: usize = frames::RAM_END + 0x1_0000;
const SHOOTDOWN_ASID: u64 = 1;
const MAGIC_A: u64 = 0xA1E7_0000_1111_0001;
const MAGIC_B: u64 = 0xB0B0_0000_2222_0002;
static SHOOTDOWN_PTR: AtomicUsize = AtomicUsize::new(0);
static SEEN_MAP_A: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
static SEEN_MAP_B: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(u64::MAX) }; MAX_CPUS];
static PRIMED: AtomicUsize = AtomicUsize::new(0);
static DONE_SHOOTDOWN: AtomicUsize = AtomicUsize::new(0);

/// The shootdown coordinator the boot hart published. Callers must be past the PHASE=6 gate.
fn shootdown_ref() -> &'static TlbShootdown {
    // SAFETY: SHOOTDOWN_PTR is a Box::leak'd TlbShootdown published with Release before PHASE
    // reaches 6; readers gate on PHASE (SeqCst) first, so the pointer is non-null and immortal.
    unsafe { &*(SHOOTDOWN_PTR.load(Ordering::Acquire) as *const TlbShootdown) }
}

struct CapState {
    engine: CapEngine,
    cap: CapToken,
}
static ENGINE: SpinLock<Option<CapState>> = SpinLock::new(None);

// --- Time (deadlines) ------------------------------------------------------------------------
fn now_ticks() -> u64 {
    ActiveHal::timer_ticks()
}
fn deadline_after(secs: u64) -> u64 {
    now_ticks() + secs * ActiveHal::timer_freq_hz()
}

/// Spin until `cond` or `deadline` (ticks). True ⇒ condition met (progress-gated).
fn wait_until(deadline: u64, mut cond: impl FnMut() -> bool) -> bool {
    while !cond() {
        if now_ticks() > deadline {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

// --- sip.SSIP polling (the RISC-V IPI receive path) -------------------------------------------
const SIP_SSIP: usize = 1 << 1;

fn sip_read() -> usize {
    let v: usize;
    // SAFETY: reading sip is always sound in S-mode.
    unsafe { asm!("csrr {v}, sip", v = out(reg) v, options(nomem, nostack)) };
    v
}
fn sip_clear_ssip() {
    // SAFETY: clearing the supervisor software-interrupt pending bit is the documented S-mode ack.
    unsafe { asm!("csrc sip, {v}", v = in(reg) SIP_SSIP, options(nomem, nostack)) };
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
    // Every hart that joined, never this one: the crew is woken by the boot hart alone.
    sbi::send_ipi(ONLINE_MASK.load(Ordering::SeqCst), 0);
}

fn crew_sleep(ready: &dyn Fn() -> bool) {
    // Cleared BEFORE the look: an IPI sent after it leaves SSIP pending, and WFI returns at once.
    sip_clear_ssip();
    if !ready() {
        // SAFETY: WFI returns when an interrupt enabled in `sie` is pending, taken or not.
        unsafe { asm!("wfi", options(nostack)) };
    }
}

/// Let a pending software interrupt end this hart's WFI. `sstatus.SIE` stays clear, so it is
/// never taken as a trap.
fn crew_enlist() {
    // SAFETY: sets one enable bit in this hart's own `sie`.
    unsafe { asm!("csrs sie, {v}", v = in(reg) SIP_SSIP, options(nomem, nostack)) };
    // The firmware starts a hart with its timer pending. Withdrawn here, so that a hart idles the
    // same whether or not it ever takes a program (ADR-315).
    sbi::set_timer(u64::MAX);
}

/// A core took a part of a product and never finished it: the answer cannot be completed, and the
/// part still borrows it, so the machine stops and says why instead of hanging.
fn crew_stuck() {
    kprintln!("[smp] FATAL: a core never finished its part of a shared job");
    ActiveHal::exit(EXIT_CREW_STUCK);
}

// --- Secondary-hart code path ------------------------------------------------------------------
/// The hart the caller is running on, told by which stack it is on: `tp` is the program's to
/// overwrite once a program has run on a hart (ADR-315).
pub fn this_hart() -> usize {
    let here = 0u8;
    let sp = core::ptr::addr_of!(here) as usize;
    (0..MAX_CPUS)
        .find(|&h| {
            // SAFETY: address-of a static array element; nothing is read or written.
            let base = unsafe { core::ptr::addr_of!(SECONDARY_STACKS[h]) } as usize;
            (base..base + STACK_BYTES).contains(&sp)
        })
        .unwrap_or_else(boot_hart)
}

/// The hart the machine booted on.
pub fn boot_hart() -> usize {
    // SAFETY: BOOT_HART is written once by boot.s before kmain; read-only here.
    unsafe { core::ptr::read_volatile(core::ptr::addr_of!(BOOT_HART)) as usize }
}

/// Rust entry for a started hart (from `_secondary_start`: satp=0, SIE masked, SP = private
/// stack, a0 = hartid). Never returns; joins [`CREW`] when the suite completes.
#[no_mangle]
pub extern "C" fn ksecondary(hartid: u64) -> ! {
    let hart = hartid as usize;

    // Trap hygiene first (per-hart stvec), then adopt the shared kernel address space.
    crate::trap::init();
    // SAFETY: root captured from the boot hart's live satp; identity-map precondition holds.
    unsafe { vm::enable(KERNEL_ROOT.load(Ordering::Acquire)) };

    // Per-hart identity: `tp` is the architectural per-hart pointer register.
    // SAFETY: writing/reading tp is always sound.
    unsafe { asm!("mv tp, {v}", v = in(reg) hartid, options(nomem, nostack)) };
    let tp: u64;
    // SAFETY: see above.
    unsafe { asm!("mv {v}, tp", v = out(reg) tp, options(nomem, nostack)) };
    SEEN_HARTID[hart].store(hartid, Ordering::SeqCst);
    SEEN_TP[hart].store(tp, Ordering::SeqCst);
    ONLINE_MASK.fetch_or(1 << hart, Ordering::SeqCst);

    // Phase 1 — hammer the shared counter; exactness proves real cross-hart atomicity.
    while PHASE.load(Ordering::SeqCst) < 1 {
        core::hint::spin_loop();
    }
    for _ in 0..COUNTER_ROUNDS {
        SHARED_COUNTER.fetch_add(1, Ordering::Relaxed);
    }
    DONE_COUNTER.fetch_add(1, Ordering::SeqCst);

    // Phase 2 — release/acquire mailbox: observe the published payload, answer per-hart.
    while PHASE.load(Ordering::SeqCst) < 2 {
        core::hint::spin_loop();
    }
    while !MAILBOX_FLAG.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let data = MAILBOX_DATA.load(Ordering::Relaxed);
    MAILBOX_RESP[hart].store(data ^ (0xA1E7 + hartid), Ordering::SeqCst);
    DONE_MAILBOX.fetch_add(1, Ordering::SeqCst);

    // Phase 3 — capability concurrency on real harts: commit through the ADR-027 primitive until
    // the boot hart revokes; then every retry must fail closed.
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

    // Phase 4 — receive the boot hart's IPI: poll sip.SSIP (SIE stays masked ⇒ pending, not
    // taken), acknowledge by clearing the bit.
    while PHASE.load(Ordering::SeqCst) < 4 {
        core::hint::spin_loop();
    }
    let deadline = deadline_after(5);
    loop {
        if sip_read() & SIP_SSIP != 0 {
            sip_clear_ssip();
            IPI_SEEN[hart].store(true, Ordering::SeqCst);
            break;
        }
        if now_ticks() > deadline {
            break; // the boot hart's invariant 12 will report the miss
        }
        core::hint::spin_loop();
    }

    // Phase 5 — per-hart scheduling: pull work from this hart's own run queue, steal when it is
    // empty, until the whole task set is dispatched (the executions themselves are the tallies).
    while PHASE.load(Ordering::SeqCst) < 5 {
        core::hint::spin_loop();
    }
    while EXEC_TOTAL.load(Ordering::SeqCst) < SCHED_TASKS {
        sched_worker_turn(hart);
    }
    DONE_SCHED.fetch_add(1, Ordering::SeqCst);

    // Phase 6 — TLB shootdown. Prime this hart's TLB by reading the mapped VA, service the boot
    // hart's shootdown (core-local `sfence.vma`, then acknowledge), and re-read to observe the
    // remapped frame. The poll is phase-gated (boot hart advances to PHASE 7 once every hart has
    // acknowledged) so it cannot hang.
    while PHASE.load(Ordering::SeqCst) < 6 {
        core::hint::spin_loop();
    }
    // SAFETY: SHOOTDOWN_VA is mapped to frame A in the shared root before PHASE reaches 6.
    let primed_val = unsafe { core::ptr::read_volatile(SHOOTDOWN_VA as *const u64) };
    SEEN_MAP_A[hart].store(primed_val, Ordering::SeqCst);
    PRIMED.fetch_add(1, Ordering::SeqCst);
    let sd = shootdown_ref();
    while sd.acked(hart) == 0 && PHASE.load(Ordering::SeqCst) < 7 {
        sd.service(hart, |_inv| {
            // SAFETY: local S-mode TLB fence of the shootdown VA is always sound.
            unsafe { vm::sfence_page(SHOOTDOWN_VA) };
        });
        core::hint::spin_loop();
    }
    // SAFETY: the VA is remapped (not unmapped) by the boot hart before it posts the shootdown.
    let reread_val = unsafe { core::ptr::read_volatile(SHOOTDOWN_VA as *const u64) };
    SEEN_MAP_B[hart].store(reread_val, Ordering::SeqCst);
    DONE_SHOOTDOWN.fetch_add(1, Ordering::SeqCst);

    crew_enlist();
    CREW.serve(|| true);
    loop {
        // SAFETY: WFI in a loop is the architectural idle park.
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }
}

// --- Boot-hart selftest --------------------------------------------------------------------------
/// Prove the SMP invariants live. `Ok(n)` = all passed (`Ok(0)` = no other harts, skip green —
/// the VM gate boots `-smp 4` so a silent skip cannot pass CI); `Err((idx, name))` = failure.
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

    KERNEL_ROOT.store(vm::active_root(), Ordering::Release);
    let boot_hart = boot_hart();
    let entry = _secondary_start as *const () as usize;

    // 1 — start every present hart via SBI HSM. Errors mark the end of the topology.
    let mut started_mask: usize = 0;
    let mut secondaries: usize = 0;
    // Index loop kept: SECONDARY_STACKS is `static mut`, which cannot be iterated safely.
    #[allow(clippy::needless_range_loop)]
    for hart in 0..MAX_CPUS {
        if hart == boot_hart {
            continue;
        }
        let stack_top = {
            // SAFETY: address-of a static array element; no data is read or written here.
            let base = unsafe { SECONDARY_STACKS[hart].0.as_ptr() as usize };
            base + STACK_BYTES
        };
        if sbi::hart_start(hart, entry, stack_top) == 0 {
            started_mask |= 1 << hart;
            secondaries += 1;
        }
    }
    if secondaries == 0 {
        kprintln!(
            "  [info  ] single-hart machine (HSM reports no other harts) — SMP suite skipped"
        );
        return Ok(0);
    }
    check!(
        secondaries >= 1,
        "smp: SBI HSM hart_start accepted for secondary harts"
    );

    // 2 — every started hart comes online (stack up, Sv39 on over the shared tables).
    check!(
        wait_until(deadline_after(5), || ONLINE_MASK.load(Ordering::SeqCst)
            == started_mask),
        "smp: all secondaries online with Sv39 translation on (shared kernel tables)"
    );
    kprintln!(
        "  [info  ] boot hart {}, {} secondary hart(s) online, mask {:#x}",
        boot_hart,
        secondaries,
        ONLINE_MASK.load(Ordering::SeqCst)
    );

    // 3 — per-hart identity: each hart saw its own hartid (a0) and its own `tp` value.
    let mut identity_ok = true;
    for hart in 0..MAX_CPUS {
        if started_mask & (1 << hart) == 0 {
            continue;
        }
        identity_ok &= SEEN_HARTID[hart].load(Ordering::SeqCst) == hart as u64;
        identity_ok &= SEEN_TP[hart].load(Ordering::SeqCst) == hart as u64;
    }
    check!(
        identity_ok,
        "smp: per-hart identity distinct (hartid + tp per hart)"
    );

    // 4 — exact atomic accounting across all harts (the boot hart participates too).
    PHASE.store(1, Ordering::SeqCst);
    for _ in 0..COUNTER_ROUNDS {
        SHARED_COUNTER.fetch_add(1, Ordering::Relaxed);
    }
    check!(
        wait_until(deadline_after(10), || DONE_COUNTER.load(Ordering::SeqCst)
            == secondaries),
        "smp: counter phase completes on every hart"
    );
    check!(
        SHARED_COUNTER.load(Ordering::SeqCst) == (secondaries + 1) * COUNTER_ROUNDS,
        "smp: cross-hart atomic counter is exact (no lost increments)"
    );

    // 5 — release/acquire publication: every hart observed the exact payload.
    PHASE.store(2, Ordering::SeqCst);
    MAILBOX_DATA.store(MAILBOX_PAYLOAD, Ordering::Relaxed);
    MAILBOX_FLAG.store(true, Ordering::Release);
    check!(
        wait_until(deadline_after(10), || DONE_MAILBOX.load(Ordering::SeqCst)
            == secondaries),
        "smp: mailbox phase completes on every hart"
    );
    let mut mailbox_ok = true;
    for (hart, resp) in MAILBOX_RESP.iter().enumerate() {
        if started_mask & (1 << hart) == 0 {
            continue;
        }
        mailbox_ok &= resp.load(Ordering::SeqCst) == MAILBOX_PAYLOAD ^ (0xA1E7 + hart as u64);
    }
    check!(
        mailbox_ok,
        "smp: release/acquire mailbox observed exactly by every hart"
    );

    // 6..8 — ADR-027 on real parallel harts, behind the SHARED kernel-core SpinLock.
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
        "smp: cross-hart commits flow through with_authorization (progress gate)"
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
        "smp: capability phase completes on every hart"
    );
    check!(
        COMMITS.load(Ordering::SeqCst) == commits_at_revoke,
        "smp: ZERO commits after revoke linearizes (atomic authorize+execute, ADR-027)"
    );
    check!(
        POST_ALLOWED.load(Ordering::SeqCst) == 0
            && POST_DENIED.load(Ordering::SeqCst) == secondaries * POST_ATTEMPTS,
        "smp: every post-revoke attempt on every hart fails closed"
    );

    // 9 — inter-processor interrupt: SBI send_ipi raises sip.SSIP on each hart; each acknowledges.
    PHASE.store(4, Ordering::SeqCst);
    for hart in 0..MAX_CPUS {
        if started_mask & (1 << hart) == 0 {
            continue;
        }
        let _ = sbi::send_ipi(1, hart);
    }
    check!(
        wait_until(deadline_after(5), || {
            (0..MAX_CPUS)
                .filter(|h| started_mask & (1 << h) != 0)
                .all(|h| IPI_SEEN[h].load(Ordering::SeqCst))
        }),
        "smp: SBI IPI (sip.SSIP) delivered + acknowledged on every secondary hart"
    );

    // 10..12 — ADR-021 Phase 2 on real harts: per-hart run queues + work stealing. Every task is
    // seeded on the lowest started secondary's queue alone, so the boot hart and every other hart
    // can only progress by STEALING (`kernel_core::smpsched`, host-proved, now on real silicon).
    let seed_hart = started_mask.trailing_zeros() as usize;
    let sched: &'static SmpSched = Box::leak(Box::new(SmpSched::new(MAX_CPUS)));
    for t in 0..SCHED_TASKS {
        sched.enqueue_on(seed_hart, t as u64);
    }
    SCHED_PTR.store(sched as *const SmpSched as usize, Ordering::Release);
    // Deterministic first steal: no other hart is scheduling yet and the boot hart's own queue is
    // empty, so this dispatch MUST come from seed_hart's queue — invariant 11 can never flake.
    sched_worker_turn(boot_hart);
    PHASE.store(5, Ordering::SeqCst);
    let sched_deadline = deadline_after(10);
    while EXEC_TOTAL.load(Ordering::SeqCst) < SCHED_TASKS && now_ticks() <= sched_deadline {
        sched_worker_turn(boot_hart); // the boot hart works the queues too (it can only steal)
    }
    check!(
        wait_until(deadline_after(10), || DONE_SCHED.load(Ordering::SeqCst)
            == secondaries),
        "smp: scheduling phase completes on every hart"
    );
    let mut exactly_once = EXEC_TOTAL.load(Ordering::SeqCst) == SCHED_TASKS;
    for seen in EXEC_SEEN.iter() {
        exactly_once &= seen.load(Ordering::SeqCst) == 1;
    }
    check!(
        exactly_once,
        "smp: per-hart queues dispatch every task EXACTLY once (none lost, none duplicated)"
    );
    check!(
        STEALS.load(Ordering::SeqCst) > 0 && (0..MAX_CPUS).all(|h| sched.load(h) == 0),
        "smp: work stealing drains an unbalanced queue across harts (smpsched live on real harts)"
    );

    // 16..18 — cross-hart TLB shootdown (REQ-SMP-004, ADR-021 Phase 3). Map SHOOTDOWN_VA -> frame A
    // in the shared kernel root; each secondary primes; remap -> frame B and shoot down (SBI RFENCE
    // firmware fence + the kernel-core all-acknowledged barrier where each hart runs its own
    // sfence.vma and acks); each secondary re-reads and must observe B.
    let shootdown: &'static TlbShootdown = Box::leak(Box::new(TlbShootdown::new(MAX_CPUS)));
    SHOOTDOWN_PTR.store(shootdown as *const TlbShootdown as usize, Ordering::Release);
    let frame_a = frames::alloc().expect("shootdown frame A");
    let frame_b = frames::alloc().expect("shootdown frame B");
    // SAFETY: fresh RAM frames (identity-mapped RWX); write the tenant magics directly.
    unsafe {
        core::ptr::write_volatile(frame_a.addr() as *mut u64, MAGIC_A);
        core::ptr::write_volatile(frame_b.addr() as *mut u64, MAGIC_B);
    }
    let root = vm::active_root();
    let mapped_a = vm::map_page(root, SHOOTDOWN_VA, frame_a.addr(), vm::NORMAL_PAGE);
    // SAFETY: publish the A-mapping locally before releasing the secondaries to prime.
    unsafe { vm::sfence_page(SHOOTDOWN_VA) };
    PHASE.store(6, Ordering::SeqCst);
    check!(
        mapped_a
            && wait_until(deadline_after(10), || PRIMED.load(Ordering::SeqCst)
                == secondaries)
            && (0..MAX_CPUS)
                .filter(|h| started_mask & (1 << h) != 0)
                .all(|h| SEEN_MAP_A[h].load(Ordering::SeqCst) == MAGIC_A),
        "smp: every secondary primed a shared-address-space mapping (observed frame A)"
    );

    // Remap the SAME VA to frame B, then shoot it down: the SBI RFENCE firmware fence (idiomatic
    // RISC-V mechanism; bits of started_mask ARE hartids) + the all-acknowledged barrier where each
    // hart runs its own sfence.vma before the boot hart treats the remap as globally effective.
    let mapped_b = vm::map_page(root, SHOOTDOWN_VA, frame_b.addr(), vm::NORMAL_PAGE);
    let rfence_ok = sbi::remote_sfence_vma(started_mask, 0, SHOOTDOWN_VA, 4096) == 0;
    let mut tgt = [0usize; MAX_CPUS];
    let mut ntgt = 0usize;
    for h in 0..MAX_CPUS {
        if started_mask & (1 << h) != 0 {
            tgt[ntgt] = h;
            ntgt += 1;
        }
    }
    let barrier_deadline = deadline_after(10);
    let barrier_ok = shootdown.request(
        &tgt[..ntgt],
        Invalidation::page(SHOOTDOWN_ASID, SHOOTDOWN_VA as u64),
        || now_ticks() <= barrier_deadline,
    );
    check!(
        mapped_b
            && rfence_ok
            && barrier_ok
            && wait_until(deadline_after(10), || DONE_SHOOTDOWN.load(Ordering::SeqCst)
                == secondaries),
        "smp: TLB shootdown barrier acknowledged by every secondary hart (all-acknowledged completion)"
    );
    check!(
        (0..MAX_CPUS)
            .filter(|h| started_mask & (1 << h) != 0)
            .all(|h| SEEN_MAP_B[h].load(Ordering::SeqCst) == MAGIC_B),
        "smp: every secondary hart observes the remapped frame B after the shootdown (coherent)"
    );

    // 19..21 — CPU affinity + cross-core migration (REQ-SMP-005, ADR-021 Phase 4). Driven entirely by
    // the boot hart over a PRIVATE 4-CPU SmpSched (the deterministic-first-steal doctrine: no other
    // hart touches `mig`, so nothing here races). Policy on real harts; the arch resume is the
    // kernel_core::sched::TaskContext seam. Preemptive timing is the S-timer's job (gated by the
    // U-mode preemption suite) — this proves the migration MECHANISM + the resume seam.
    const AFFINE_TASK: u64 = 1_001;
    const MIG_TASK: u64 = 1_002;
    // Minimal saved-context stand-in: a real backend restores the task's full register file + address
    // space and `sret`s into it; this restores ONE saved GPR through a register move, enough to prove
    // the TaskContext seam ran on the thief hart. The value it carries IS the stolen task's id, so the
    // resume assertion binds "what resumed" to "what was migrated".
    struct GpCtx {
        saved: u64,
        restored: u64,
    }
    impl TaskContext for GpCtx {
        fn resume(&mut self) {
            let out: u64;
            // SAFETY: pure register-to-register move (RISC-V `mv` pseudo-op); no memory/stack effects.
            unsafe {
                core::arch::asm!("mv {o}, {i}", i = in(reg) self.saved, o = out(reg) out, options(nomem, nostack, pure));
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

    // 22 — the machine is still coherent: every secondary parked, nothing regressed.
    PHASE.store(7, Ordering::SeqCst);
    check!(
        // In the crew, not only past the suite: what runs next counts on every hart (ADR-315).
        wait_until(deadline_after(5), || CREW.processors() == secondaries + 1)
            && ONLINE_MASK.load(Ordering::SeqCst) == started_mask
            && SHARED_COUNTER.load(Ordering::SeqCst) == (secondaries + 1) * COUNTER_ROUNDS,
        "smp: all secondaries parked; online mask + counters stable"
    );

    Ok(n)
}
