//! EL0 user-mode, the capability-gated syscall boundary, and cooperative multitasking
//! (PRD P5, mm bricks 3–5).
//!
//! WHY THIS MATTERS: until this layer every invariant was re-proved *in kernel space* (EL1) —
//! the benchmark's own honesty note says the measured loop "crosses no privilege/address-space
//! boundary," so isolation was logical, not hardware-enforced. This module makes the boundary
//! REAL: it drops the CPU to **EL0** (unprivileged), runs genuinely less-privileged instruction
//! streams in EL0-only pages, and lets them reach the OS through one door — an `svc` trap that
//! lands in the EL1 vector and is authorized by the **same `CapEngine`** the deterministic
//! pipeline uses. It then gives each process its **own TTBR0 address space** (isolation across
//! processes, not just EL0-vs-EL1) and, finally, **context-switches** between EL0 tasks under a
//! round-robin scheduler — the first executed Aletheia multitasking.
//!
//! ONE TRAP PATH (save-first). Every EL0 entry to `0x400` saves the FULL register file
//! (x0–x30 + ELR + SPSR + SP_EL0) into the running task's `TrapFrame` BEFORE touching anything,
//! then decodes `ESR_EL1.EC` and dispatches. `resume_frame` restores a whole frame and `eret`s,
//! so a task resumes *after* its yield — the same primitive both starts a fresh task and resumes
//! a preempted one. `TPIDR_EL1` holds the current frame pointer; `TPIDR_EL0` is the save-time
//! scratch. This unification means the capability/isolation invariants and the scheduler all run
//! through one audited trap path.
//!
//! SCHEDULING — both cooperative (tasks `SYS_YIELD`) and PREEMPTIVE: a GICv2 + EL1 generic-timer
//! IRQ (vector `0x480`) preempts non-yielding EL0 tasks and the round-robin scheduler switches
//! them, each resuming with full register state. Contract-honest (ADR-010): every line executes
//! under QEMU and is asserted by `usermode::selftest()`; an *unexpected* fault stays fatal
//! (`exit 102`), the preemption test's task loop is *bounded* so a dead timer fails cleanly rather
//! than hanging, and `-machine virt,gic-version=2` is pinned. aarch64 dev backend only; the
//! `#[path]`-shared `spine.rs` is untouched. Requires the MMU (`vm::enable`).
use crate::spine::{CapEngine, CapToken, Constraints, Decision, Scope, Store, Target};
use crate::{frames, vm};
use alloc::vec::Vec;
use core::arch::{asm, global_asm};
use core::ptr::{addr_of, addr_of_mut};
// REQ-KERN-005: the aarch64 target DRIVES the shared arch-independent scheduling policy from
// kernel-core rather than hand-rolling its own rotation. kernel-core decides which task runs next;
// this module performs only the context-switch MECHANISM (resume_frame + address-space switch).
use kernel_core::frameown::Owner;
use kernel_core::sched::{RoundRobin, TaskId, TaskState};
use kernel_core::syscall::{
    pack_process_info, Syscall, SYS_BRK, SYS_CLOCK, SYS_EMIT, SYS_EXIT, SYS_FS_LIST, SYS_FS_READ,
    SYS_FS_WRITE, SYS_NET_ACCEPT, SYS_NET_CONNECT, SYS_NET_LISTEN, SYS_NET_RECV, SYS_NET_SEND,
    SYS_POLL_INPUT, SYS_PRESENT, SYS_PROCESS_INFO, SYS_READ_INPUT, SYS_RECV, SYS_SEND, SYS_SLEEP,
    SYS_UDP_RECV, SYS_UDP_SEND, SYS_WRITE_CONSOLE, SYS_YIELD,
};
// REQ-IPC-008: the shared grant-table is the arch-independent authority/lifecycle layer over a
// shared-memory region; THIS target's `vm.rs` performs the real page mapping into each address space.
use kernel_core::grant::{GrantTable, ShareMode};
// REQ-IPC-009: the shared priority-inheritance scheduler drives the dispatch decision when a
// high-priority EL0 task blocks on the endpoint a low-priority task must service.
use kernel_core::priosched::{Endpoint, Priority, PriorityScheduler};

global_asm!(
    r#"
.section .text

// resume_frame(frame: *mut TrapFrame /*x0*/)
// Save the caller's (scheduler/trial) callee-saved context so the 0x400 handler can resume it,
// set TPIDR_EL1 = the frame so a trap saves back into it, restore the whole frame, and ERET to
// EL0. Starts a fresh task and resumes a yielded one identically.
.global resume_frame
resume_frame:
    adrp    x9, KERNEL_CTX
    add     x9, x9, :lo12:KERNEL_CTX
    mov     x10, sp
    stp     x19, x20, [x9, #0]
    stp     x21, x22, [x9, #16]
    stp     x23, x24, [x9, #32]
    stp     x25, x26, [x9, #48]
    stp     x27, x28, [x9, #64]
    stp     x29, x30, [x9, #80]
    str     x10, [x9, #96]
    msr     tpidr_el1, x0           // current-frame pointer for the trap handler
    // No register carries one program's data to the next (ADR-330). TPIDR_EL0 comes from the
    // frame; TPIDRRO_EL0 is zero; CNTKCTL_EL1 = 0 refuses the counters and timers, MDSCR_EL1.TDCC
    // the debug channel, PMUSERENR_EL0 = 0 the performance monitors, where there are any.
    ldr     x1, [x0, #272]
    msr     tpidr_el0, x1
    msr     tpidrro_el0, xzr
    msr     cntkctl_el1, xzr
    mov     x1, #(1 << 12)          // MDSCR_EL1.TDCC
    msr     mdscr_el1, x1
    mrs     x1, id_aa64dfr0_el1
    ubfx    x1, x1, #8, #4          // PMUVer
    cbz     x1, 1f
    msr     pmuserenr_el0, xzr
1:
    ldr     x1, [x0, #248]          // SP_EL0
    msr     sp_el0, x1
    ldr     x1, [x0, #256]          // ELR_EL1 (resume PC)
    msr     elr_el1, x1
    ldr     x1, [x0, #264]          // SPSR_EL1 (PSTATE)
    msr     spsr_el1, x1
    ldp     x1,  x2,  [x0, #8]
    ldp     x3,  x4,  [x0, #24]
    ldp     x5,  x6,  [x0, #40]
    ldp     x7,  x8,  [x0, #56]
    ldp     x9,  x10, [x0, #72]
    ldp     x11, x12, [x0, #88]
    ldp     x13, x14, [x0, #104]
    ldp     x15, x16, [x0, #120]
    ldp     x17, x18, [x0, #136]
    ldp     x19, x20, [x0, #152]
    ldp     x21, x22, [x0, #168]
    ldp     x23, x24, [x0, #184]
    ldp     x25, x26, [x0, #200]
    ldp     x27, x28, [x0, #216]
    ldp     x29, x30, [x0, #232]
    // CPACR_EL1 = 0: every FP, SIMD, FPCR or FPSR use at EL0 traps (ADR-325). The softfloat
    // kernel has none of its own.
    msr     cpacr_el1, xzr
    ldr     x0, [x0, #0]            // x0 last (was the frame base)
    isb
    eret

// resume_return: restore the caller's context saved by resume_frame and RET to it. The 0x400
// handler branches here after dispatch — a non-local resume back into the scheduler/trial.
.global resume_return
resume_return:
    adrp    x9, KERNEL_CTX
    add     x9, x9, :lo12:KERNEL_CTX
    ldp     x19, x20, [x9, #0]
    ldp     x21, x22, [x9, #16]
    ldp     x23, x24, [x9, #32]
    ldp     x25, x26, [x9, #48]
    ldp     x27, x28, [x9, #64]
    ldp     x29, x30, [x9, #80]
    ldr     x10, [x9, #96]
    mov     sp, x10
    ret

// SAVE-FIRST: stash the full register file into the current frame (TPIDR_EL1) before any clobber,
// keeping x0 on the EL1 stack meanwhile. Shared by the synchronous (svc/fault) and IRQ entries.
.macro SAVE_EL0_FRAME
    str     x0, [sp, #-16]!         // x0 waits on the EL1 stack: TPIDR_EL0 is the program's (ADR-330)
    mrs     x0, tpidr_el1           // x0 = current frame base
    stp     x1,  x2,  [x0, #8]
    stp     x3,  x4,  [x0, #24]
    stp     x5,  x6,  [x0, #40]
    stp     x7,  x8,  [x0, #56]
    stp     x9,  x10, [x0, #72]
    stp     x11, x12, [x0, #88]
    stp     x13, x14, [x0, #104]
    stp     x15, x16, [x0, #120]
    stp     x17, x18, [x0, #136]
    stp     x19, x20, [x0, #152]
    stp     x21, x22, [x0, #168]
    stp     x23, x24, [x0, #184]
    stp     x25, x26, [x0, #200]
    stp     x27, x28, [x0, #216]
    stp     x29, x30, [x0, #232]
    ldr     x1, [sp], #16           // recover original x0
    str     x1, [x0, #0]
    mrs     x1, tpidr_el0
    str     x1, [x0, #272]
    mrs     x1, sp_el0
    str     x1, [x0, #248]
    mrs     x1, elr_el1
    str     x1, [x0, #256]
    mrs     x1, spsr_el1
    str     x1, [x0, #264]
.endm

// Vector 0x400 (Lower EL, AArch64, Synchronous). Save, then decode ESR_EL1.EC: SVC(0x15) ->
// el0_trap(num=x8, arg=x0); Data or Instruction Abort from the lower EL (0x24, 0x20) ->
// el0_data_abort(FAR). Everything else arriving HERE was raised by EL0 code - an undefined
// instruction, BRK, an alignment fault, a trapped system-register access - so it is that task's
// fault and goes to the supervisor (ADR-202), never to the fatal catch-all.
.global el0_sync_entry
el0_sync_entry:
    SAVE_EL0_FRAME
    mrs     x1, esr_el1
    lsr     x1, x1, #26
    and     x1, x1, #0x3f
    cmp     x1, #0x15
    b.eq    30f
    cmp     x1, #0x24
    b.eq    40f
    cmp     x1, #0x20
    b.eq    40f
    mov     x0, x1                  // x0 = exception class
    mrs     x1, elr_el1             // x1 = the faulting instruction's address
    bl      el0_contained_exception
    b       resume_return
30: mov     x2, x0                  // x2 = frame base
    ldr     x0, [x2, #64]           // num = saved x8
    ldr     x1, [x2, #0]            // arg = saved x0
    bl      el0_trap
    b       resume_return
40: mrs     x0, far_el1
    bl      el0_data_abort
    b       resume_return

// Vector 0x480 (Lower EL, AArch64, IRQ). Save the preempted task's full frame, then hand off to
// the Rust IRQ handler (ack GIC, re-arm timer, EOI, mark preempted) and resume the scheduler.
.global el0_irq_entry
el0_irq_entry:
    SAVE_EL0_FRAME
    bl      el0_irq
    b       resume_return
"#
);

extern "C" {
    /// Restore a full `TrapFrame` and `eret` to EL0; returns (via `resume_return`) when the task
    /// traps back and the handler resumes the caller.
    fn resume_frame(frame: *mut TrapFrame);
    /// The EL1 vector table (from `vectors.s`); its address goes into `VBAR_EL1`.
    static exc_vectors: u8;
}

/// A full EL0 register context. `#[repr(C)]` fixes the byte offsets the trap asm hard-codes:
/// `regs[N]` at `N*8`, `sp` at 248, `elr` at 256, `spsr` at 264.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct TrapFrame {
    regs: [u64; 31], // x0..x30
    sp: u64,         // SP_EL0
    elr: u64,        // ELR_EL1 (resume PC)
    spsr: u64,       // SPSR_EL1 (PSTATE)
    tpidr: u64,      // TPIDR_EL0, the program's own; zero for a new one
}

/// SPSR for a fresh EL0 task: M = EL0t (AArch64), DAIF masked.
const SPSR_EL0T: u64 = 0x3C0;
/// SPSR for a *preemptible* EL0 task: EL0t with the IRQ mask (I, bit 7) CLEAR, so the timer
/// interrupt is delivered while the task runs. D/A/F stay masked.
const SPSR_EL0T_IRQ: u64 = 0x340;

impl TrapFrame {
    const fn zeroed() -> Self {
        TrapFrame {
            regs: [0; 31],
            sp: 0,
            elr: 0,
            spsr: 0,
            tpidr: 0,
        }
    }
    /// A fresh-task frame: entry PC, EL0 stack top, primed `x0`/`x8`, EL0t PSTATE.
    fn new_entry(entry: usize, sp: usize, x0: u64, x8: u64) -> Self {
        let mut f = Self::zeroed();
        f.regs[0] = x0;
        f.regs[8] = x8;
        f.sp = sp as u64;
        f.elr = entry as u64;
        f.spsr = SPSR_EL0T;
        f
    }
}

/// Callee-saved kernel context stash used by `resume_frame`/`resume_return`. 13 × u64: x19..x30
/// (pairs at byte offsets 0..80) then SP at offset 96. One resume is ever in flight, so one slot.
#[no_mangle]
static mut KERNEL_CTX: [u64; 13] = [0; 13];

// Capability-secure kernel IPC: send a message body to the kernel endpoint / receive one from it.
// Both are authorized by the SAME `CapEngine` (`ipc.send` / `ipc.recv` capabilities) — the message
// crosses process boundaries only through the kernel, never shared memory. (A section note, kept
// as a plain comment: as doc comments they were attributed to the constants below.)

/// Virtual addresses for one process's pages — past the identity-mapped RAM (so they are unmapped
/// until we map them, proving they are real EL0-only mappings, not identity RAM).
const USER_CODE_VA: usize = 0x5000_0000;
const USER_STACK_VA: usize = 0x5000_1000;
const USER_STACK_TOP: usize = USER_STACK_VA + frames::FRAME_SIZE;

/// A per-process private data page VA (same 2 MiB block, distinct L3 slot) for the cross-process
/// isolation test: mapped in process A's space, deliberately absent from process B's.
const VA_P: usize = 0x5000_3000;

// ---------------------------------------------------------------------------
// One-shot trial state (capability + isolation invariants) — reached by the handlers.
// ---------------------------------------------------------------------------

/// Single-threaded kernel (secondary harts parked); one excursion at a time.
struct Trial {
    engine: CapEngine,
    store: Store,
    caps: Vec<CapToken>,
    action: &'static str,
    /// When set, a Data Abort from EL0 is the *expected* isolation test, not a fatal bug.
    armed: bool,
    // outcomes, read back after the excursion returns
    allowed: bool,
    isolation_held: bool,
    fault_va: usize,
}

static mut CURRENT: Option<Trial> = None;
static mut PROCESS_INFO_RESULT: u64 = u64::MAX;

/// SAFETY: single-threaded; `CURRENT` is set immediately before an excursion and mutated only by
/// the handler that excursion drives. No concurrent access exists.
#[inline]
fn current() -> Option<&'static mut Trial> {
    unsafe { (*addr_of_mut!(CURRENT)).as_mut() }
}

// ---------------------------------------------------------------------------
// Capability-secure kernel IPC endpoint (a single-slot mailbox). A `SYS_SEND` deposits a body here;
// a `SYS_RECV` drains it. Because sender and receiver run in SEPARATE TTBR0 address spaces, the
// only path the body can travel is THROUGH this kernel object — never shared user memory.
// ---------------------------------------------------------------------------

/// The kernel endpoint's single message slot (`None` = empty).
static mut ENDPOINT: Option<u64> = None;
/// The body the most recent authorized `SYS_RECV` drained from the endpoint.
static mut IPC_RECEIVED: u64 = 0;
/// When true (only during `run_blocking_ipc`), an authorized `SYS_RECV` on an EMPTY endpoint records
/// that the caller must BLOCK (via `IPC_RECV_BLOCKED`) instead of returning fail-value immediately —
/// the scheduler then deschedules it until a `SYS_SEND` wakes it. Default false ⇒ every other test
/// keeps the original non-blocking mailbox semantics untouched.
static mut IPC_BLOCK_MODE: bool = false;
/// Set by the `SYS_RECV` handler when it blocked the caller on an empty endpoint (read by the
/// blocking-IPC scheduler after the excursion returns, to move the task to the Blocked state).
static mut IPC_RECV_BLOCKED: bool = false;

// ---------------------------------------------------------------------------
// Scheduler state (multitasking invariants).
// ---------------------------------------------------------------------------

/// What the last-resumed task did, read by the scheduler after `resume_frame` returns.
struct SchedState {
    last_magic: u64,
    exited: bool,
    /// Set by the IRQ handler: the task was involuntarily preempted by the timer (not a yield/exit).
    preempted: bool,
}
static mut SCHED: SchedState = SchedState {
    last_magic: 0,
    exited: false,
    preempted: false,
};

/// A task control block: its resumable register frame and run state. (The register-magic each
/// task must keep presenting lives in the `magics` table + the stub code, not here.)
#[derive(Clone, Copy)]
struct Tcb {
    frame: TrapFrame,
    done: bool,
}
impl Tcb {
    const fn new() -> Self {
        Tcb {
            frame: TrapFrame::zeroed(),
            done: false,
        }
    }
}
const NTASK: usize = 2;
static mut TCBS: [Tcb; NTASK] = [Tcb::new(); NTASK];

/// Trap dispatch — the capability-gated syscall AND the scheduler hooks, over one path.
/// `SYS_EMIT` runs the one-shot capability check (records an event on Allow); `SYS_YIELD`/
/// `SYS_EXIT` report to the scheduler (carrying the task's register-magic as `arg`).
#[no_mangle]
pub extern "C" fn el0_trap(num: u64, arg: u64, frame: *mut TrapFrame) -> u64 {
    if Syscall::decode(num).is_none() {
        return u64::MAX;
    }
    match num {
        SYS_FS_READ | SYS_FS_WRITE | SYS_FS_LIST | SYS_NET_CONNECT | SYS_NET_SEND
        | SYS_NET_RECV | SYS_NET_LISTEN | SYS_NET_ACCEPT | SYS_UDP_SEND | SYS_UDP_RECV
        | SYS_READ_INPUT => {
            // Admitted here, served by the run loop once the program is off the CPU (ADR-207).
            // SAFETY: `frame` is the saved register file; x1..x3 are the other three arguments.
            // The grant and the pending slot belong to the program running now.
            unsafe {
                let f = &*frame;
                match kernel_core::progout::admit_fs(
                    num,
                    (*addr_of!(PROGRAM_GRANT)).as_ref(),
                    [arg, f.regs[1], f.regs[2], f.regs[3]],
                    *addr_of!(PROGRAM_WINDOW_NOW),
                ) {
                    Some(req) => {
                        *addr_of_mut!(PENDING_FS) = Some(req);
                        0
                    }
                    None => {
                        (*frame).regs[0] = u64::MAX;
                        u64::MAX
                    }
                }
            }
        }
        SYS_CLOCK => {
            use crate::hal::{ActiveHal, Hal};
            // The machine's monotonic clock (ADR-222), answered here: it reads a counter and
            // touches nothing of the program's. The result goes back in the saved x0.
            let ns = ActiveHal::ticks_to_ns(ActiveHal::timer_ticks());
            // SAFETY: `frame` is the register file `el0_sync_entry` saved for this trap.
            unsafe { (*frame).regs[0] = ns };
            ns
        }
        SYS_SLEEP => {
            // The turn ends here; the run loop records the sleep on the program's slot (ADR-287).
            // SAFETY: `frame` is the saved register file; the pending slot belongs to the program
            // running now.
            unsafe {
                *addr_of_mut!(PENDING_SLEEP) = Some(arg);
                (*frame).regs[0] = 0;
            }
            0
        }
        SYS_BRK => {
            // A query is answered here; growth is mapped by the run loop, which holds the
            // program's frames (ADR-230). The result goes back in the saved x0.
            // SAFETY: `frame` is the saved register file; the window and the pending slot belong
            // to the program running now.
            unsafe {
                let r = match kernel_core::progout::admit_brk(*addr_of!(PROGRAM_WINDOW_NOW), arg) {
                    Some(kernel_core::progout::Brk::Now(top)) => top,
                    Some(kernel_core::progout::Brk::Grow(pages)) => {
                        *addr_of_mut!(PENDING_BRK) = Some(pages);
                        0
                    }
                    None => u64::MAX,
                };
                (*frame).regs[0] = r;
                r
            }
        }
        SYS_POLL_INPUT => {
            // Admitted here, answered by the run loop from the program's window (ADR-216).
            // SAFETY: the grant and the pending flag belong to the program running now.
            unsafe {
                if kernel_core::progout::admit_poll((*addr_of!(PROGRAM_GRANT)).as_ref()) {
                    *addr_of_mut!(PENDING_POLL) = true;
                    0
                } else {
                    (*frame).regs[0] = u64::MAX;
                    u64::MAX
                }
            }
        }
        SYS_PRESENT => {
            // Admitted here, served by the run loop once the program is off the CPU (ADR-215).
            // SAFETY: `frame` is the saved register file; x1 and x2 are the width and height. The
            // grant and the pending slot belong to the program running now.
            unsafe {
                let f = &*frame;
                match kernel_core::progout::admit_present(
                    (*addr_of!(PROGRAM_GRANT)).as_ref(),
                    arg,
                    f.regs[1],
                    f.regs[2],
                    *addr_of!(PROGRAM_WINDOW_NOW),
                ) {
                    Some(req) => {
                        *addr_of_mut!(PENDING_PRESENT) = Some(req);
                        0
                    }
                    None => {
                        (*frame).regs[0] = u64::MAX;
                        u64::MAX
                    }
                }
            }
        }
        SYS_WRITE_CONSOLE => {
            // SAFETY: `frame` is the register file `el0_sync_entry` saved and passed in x2; x1 is
            // the length. The grant and sink belong to the program running now (single-threaded).
            // The result goes back in the saved x0: this entry path returns nothing to EL0 itself.
            unsafe {
                let len = (*frame).regs[1];
                let kept = kernel_core::progout::serve_write(
                    (*addr_of!(PROGRAM_GRANT)).as_ref(),
                    &mut *addr_of_mut!(PROGRAM_OUT),
                    arg,
                    len,
                    USER_CODE_VA as u64,
                    (*addr_of!(PROGRAM_WINDOW_NOW)).end(),
                    // SAFETY: the range lies inside the program's window, which IS its two mapped
                    // pages (asserted at `PROGRAM_WINDOW`), and this trap runs in its address space
                    // (TTBR0 is switched back only after the slice returns).
                    |r| core::slice::from_raw_parts(r.addr() as *const u8, r.len()),
                );
                (*frame).regs[0] = kept;
                kept
            }
        }
        SYS_EMIT => {
            let t = match current() {
                Some(t) => t,
                None => return u64::MAX,
            };
            match t.engine.evaluate(t.action, &Target::default(), &t.caps) {
                Decision::Allow => {
                    t.store.record_event(t.action, "el0-process");
                    t.allowed = true;
                    0
                }
                _ => {
                    t.allowed = false;
                    u64::MAX
                }
            }
        }
        SYS_YIELD => {
            sched_report(arg, false);
            0
        }
        SYS_EXIT => {
            sched_report(arg, true);
            0
        }
        SYS_PROCESS_INFO => {
            let t = match current() {
                Some(t) => t,
                None => return u64::MAX,
            };
            match t.engine.evaluate(
                Syscall::ProcessInfo
                    .capability()
                    .unwrap_or("process.inspect"),
                &Target::default(),
                &t.caps,
            ) {
                Decision::Allow => {
                    t.allowed = true;
                    let response =
                        pack_process_info(supervisor().terminated(), supervisor().escalations());
                    unsafe { *addr_of_mut!(PROCESS_INFO_RESULT) = response };
                    response
                }
                _ => {
                    t.allowed = false;
                    u64::MAX
                }
            }
        }
        SYS_SEND => {
            // Authorize with the SAME CapEngine, then deposit `arg` into the kernel endpoint.
            let t = match current() {
                Some(t) => t,
                None => return u64::MAX,
            };
            match t.engine.evaluate(t.action, &Target::default(), &t.caps) {
                Decision::Allow => {
                    // SAFETY: single-threaded; only the running task's trap writes the endpoint.
                    unsafe { *addr_of_mut!(ENDPOINT) = Some(arg) };
                    t.allowed = true;
                    0
                }
                _ => {
                    t.allowed = false;
                    u64::MAX
                }
            }
        }
        SYS_RECV => {
            // Authorize, then drain the kernel endpoint into IPC_RECEIVED and hand the body back.
            let t = match current() {
                Some(t) => t,
                None => return u64::MAX,
            };
            match t.engine.evaluate(t.action, &Target::default(), &t.caps) {
                Decision::Allow => {
                    t.allowed = true;
                    // SAFETY: single-threaded; only the running task's trap touches the endpoint.
                    let msg = unsafe { (*addr_of_mut!(ENDPOINT)).take() };
                    match msg {
                        Some(body) => {
                            unsafe { *addr_of_mut!(IPC_RECEIVED) = body };
                            body
                        }
                        None => {
                            // Empty endpoint. In blocking mode, signal the scheduler to deschedule
                            // this caller until a SYS_SEND wakes it; otherwise keep the original
                            // non-blocking semantics (return fail-value).
                            if unsafe { IPC_BLOCK_MODE } {
                                unsafe { *addr_of_mut!(IPC_RECV_BLOCKED) = true };
                            }
                            u64::MAX
                        }
                    }
                }
                _ => {
                    t.allowed = false;
                    u64::MAX
                }
            }
        }
        _ => u64::MAX, // unknown syscall — fail closed
    }
}

/// Record what the running task reported this slice.
fn sched_report(magic: u64, exited: bool) {
    // SAFETY: single-threaded; only the running task's trap writes this, read by the scheduler
    // after the excursion returns.
    unsafe {
        let s = &mut *addr_of_mut!(SCHED);
        s.last_magic = magic;
        s.exited = exited;
    }
}

/// The task supervisor (REQ-REL-002, ADR-042). An UNEXPECTED user fault used to end the boot; now it
/// terminates that task and the system continues — the same policy `kernel-core` applies on every target.
static mut SUPERVISOR: kernel_core::supervisor::Supervisor =
    kernel_core::supervisor::Supervisor::new();
/// The id the supervisor knows the running excursion by (one runs at a time here). Left at 0 on this
/// target: no excursion here takes an UNDECLARED fault yet, so nothing has needed a distinct id. The
/// x86-64 backend bumps it per excursion because its suite deliberately kills one.
static mut CURRENT_TASK: u64 = 0;

/// Read-only view of the supervisor, for the boot invariants.
///
/// SAFETY: single-threaded, interrupts masked for the suite; no concurrent access exists.
pub fn supervisor() -> &'static kernel_core::supervisor::Supervisor {
    unsafe { &*core::ptr::addr_of!(SUPERVISOR) }
}

/// Ask the supervisor about an UNEXPECTED user fault. Returns true if the task was terminated and the
/// caller may abandon it and continue; false means escalate (the caller then exits).
fn supervise_user_fault(fault_va: usize) -> bool {
    use kernel_core::faultclass::{classify, kind_name, verdict, Fault};
    use kernel_core::sched::TaskId;
    use kernel_core::supervisor::SupervisorAction;
    // This path is reached only from a user-privilege abort, so the fault is a user fault by
    // construction; the classifier says what KIND, which is what the log needs and the policy consumes.
    let f = Fault {
        present: false,
        write: false,
        user: true,
        exec: false,
        reserved_bit: false,
        from_kernel: false,
        unrecognized: None,
    };
    let kind = classify(&f);
    // SAFETY: single-threaded; only this dispatcher mutates the supervisor.
    let (action, id) = unsafe {
        let id = TaskId(*core::ptr::addr_of!(CURRENT_TASK));
        (
            (*core::ptr::addr_of_mut!(SUPERVISOR)).on_fault(Some(id), kind, verdict(kind)),
            id,
        )
    };
    match action {
        SupervisorAction::TaskTerminated(reason) => {
            kprintln!(
                "[usermode] user fault at {:#x} -> {} : task {} TERMINATED ({:?}); system continues",
                fault_va,
                kind_name(kind),
                id.0,
                reason
            );
            true
        }
        SupervisorAction::Escalate(k) => {
            kprintln!(
                "[usermode] user fault at {:#x} ESCALATED ({})",
                fault_va,
                kind_name(k)
            );
            false
        }
    }
}

/// Every other synchronous exception from EL0 (ADR-202): the instruction at `elr` was the task's
/// own, so the task is terminated by the same supervisor policy an undeclared abort gets (built
/// the way x86-64's `#UD` builds it). Escalation, which only a kernel inconsistency produces, stays
/// fatal.
#[no_mangle]
pub extern "C" fn el0_contained_exception(ec: u64, elr: u64) {
    use kernel_core::faultclass::{classify, kind_name, verdict, Fault};
    use kernel_core::sched::TaskId;
    use kernel_core::supervisor::SupervisorAction;
    let f = Fault {
        present: true,
        write: false,
        user: true,
        exec: true,
        reserved_bit: false,
        from_kernel: false,
        unrecognized: None,
    };
    let kind = classify(&f);
    // SAFETY: single-threaded; only this dispatcher mutates the supervisor.
    let (action, id) = unsafe {
        let id = TaskId(*core::ptr::addr_of!(CURRENT_TASK));
        (
            (*core::ptr::addr_of_mut!(SUPERVISOR)).on_fault(Some(id), kind, verdict(kind)),
            id,
        )
    };
    match action {
        SupervisorAction::TaskTerminated(reason) => kprintln!(
            "[usermode] EL0 exception class {:#x} at {:#x} -> {} : task {} TERMINATED ({:?}); system continues",
            ec,
            elr,
            kind_name(kind),
            id.0,
            reason
        ),
        SupervisorAction::Escalate(k) => {
            kprintln!("[usermode] EL0 exception class {:#x} ESCALATED ({})", ec, kind_name(k));
            crate::semihosting::exit(102);
        }
    }
}

/// Data-abort dispatch. An armed isolation trial treats an EL0 fault as the expected proof and
/// resumes; any UNEXPECTED abort stays fatal (`exit 102`) so bugs cannot hide here.
#[no_mangle]
pub extern "C" fn el0_data_abort(far: u64) -> u64 {
    match current() {
        Some(t) if t.armed => {
            t.isolation_held = true;
            t.fault_va = far as usize;
            t.armed = false;
            0
        }
        _ => {
            // Unexpected EL0 abort: to the supervisor (REQ-REL-002, ADR-042). Returning 0 here abandons
            // the task and resumes the scheduler — the same path the armed trial takes — so a user fault
            // costs one task instead of the boot.
            if supervise_user_fault(far as usize) {
                0
            } else {
                crate::semihosting::exit(102);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// GICv2 + generic timer — the interrupt path that drives INVOLUNTARY preemption.
// QEMU 'virt' GICv2: distributor @ 0x0800_0000, CPU interface @ 0x0801_0000 (already Device-mapped
// in the peripheral GiB by vm.rs). The EL1 physical timer is PPI INTID 30. Requires the machine to
// expose a GICv2 (pin `-machine virt,gic-version=2`).
// ---------------------------------------------------------------------------

const GICD_BASE: usize = 0x0800_0000;
const GICC_BASE: usize = 0x0801_0000;
const GICD_CTLR: usize = 0x000;
const GICD_ISENABLER: usize = 0x100;
const GICD_ISPENDR: usize = 0x200;
const GICD_ITARGETSR: usize = 0x800;
const GICD_ICENABLER: usize = 0x180;
const GICD_IPRIORITYR: usize = 0x400;
const GICC_CTLR: usize = 0x000;
const GICC_PMR: usize = 0x004;
const GICC_IAR: usize = 0x00C;
const GICC_EOIR: usize = 0x010;
/// Real timer interrupts taken since boot — the monotone clock the resident governor is driven
/// by on this target (ADR-167).
static TIMER_IRQS: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Reported die temperature, in milli-degrees C. A STAND-IN, and named as one: QEMU 'virt'
/// exposes no thermal sensor to a guest, so the handler reports a fixed benign temperature rather
/// than inventing a curve. The power contract still owns what a trip would mean (ADR-056).
const THERMAL_STANDIN_MC: i32 = 40_000;

const TIMER_INTID: u32 = 30; // EL1 physical timer PPI
const SPURIOUS: u32 = 1023;
/// Preemption slice length in timer ticks (CNTFRQ ~62.5 MHz on QEMU 'virt' → ~8 ms). Value is not
/// correctness-critical: a deadline missed while the scheduler runs at EL1 just fires on the next
/// `eret` to EL0 — re-arming `CNTP_TVAL` each IRQ guarantees the next task gets a fresh full slice.
const TIMER_SLICE: u64 = 500_000;

#[inline]
fn gicd_w32(off: usize, v: u32) {
    // SAFETY: GICD is a valid Device-mapped MMIO register at a fixed platform address.
    unsafe { core::ptr::write_volatile((GICD_BASE + off) as *mut u32, v) };
}
#[inline]
fn gicc_w32(off: usize, v: u32) {
    // SAFETY: GICC is a valid Device-mapped MMIO register at a fixed platform address.
    unsafe { core::ptr::write_volatile((GICC_BASE + off) as *mut u32, v) };
}
#[inline]
fn gicc_r32(off: usize) -> u32 {
    // SAFETY: GICC is a valid Device-mapped MMIO register at a fixed platform address.
    unsafe { core::ptr::read_volatile((GICC_BASE + off) as *const u32) }
}

/// Bring up the GIC to deliver the timer PPI. Order matters (advisor + GICv2 spec): enable the
/// distributor, give the timer INTID top priority (0x00), enable that INTID, open the CPU
/// interface's priority mask (PMR=0xF0; a source is delivered only if its priority < PMR), then
/// enable the CPU interface.
fn gic_init() {
    gicd_w32(GICD_CTLR, 1); // enable group 0
                            // IPRIORITYR is byte-addressed per INTID.
                            // SAFETY: valid Device-mapped byte register for INTID 30.
    unsafe {
        core::ptr::write_volatile(
            (GICD_BASE + GICD_IPRIORITYR + TIMER_INTID as usize) as *mut u8,
            0x00,
        )
    };
    gicd_w32(
        GICD_ISENABLER + (TIMER_INTID as usize / 32) * 4,
        1 << (TIMER_INTID % 32),
    );
    gicc_w32(GICC_PMR, 0xF0);
    gicc_w32(GICC_CTLR, 1);
}

/// Make the console's interrupt pending for this CPU, as a byte arriving would (boot suite only).
fn pend_console_irq() {
    let id = crate::conirq::UART_INTID as usize;
    // SAFETY: IPRIORITYR and ITARGETSR are byte-addressed per INTID; both are valid Device registers.
    unsafe {
        // Below the timer's priority, and CPU 0, as `conirq::init` sets them.
        core::ptr::write_volatile((GICD_BASE + GICD_IPRIORITYR + id) as *mut u8, 0x10);
        core::ptr::write_volatile((GICD_BASE + GICD_ITARGETSR + id) as *mut u8, 0x01);
    }
    gicd_w32(GICD_ISENABLER + (id / 32) * 4, 1 << (id % 32));
    gicd_w32(GICD_ISPENDR + (id / 32) * 4, 1 << (id % 32));
}

/// Tear the GIC + timer back down so the later benchmark (EL1, IRQ-masked) is unperturbed.
fn gic_teardown() {
    timer_disable();
    gicd_w32(
        GICD_ICENABLER + (TIMER_INTID as usize / 32) * 4,
        1 << (TIMER_INTID % 32),
    );
    // This core's interface only: the distributor also wakes the other cores (ADR-285).
    gicc_w32(GICC_CTLR, 0);
}

/// Arm the EL1 physical timer to fire `TIMER_SLICE` ticks from now (enabled, unmasked).
fn timer_arm() {
    // SAFETY: CNTP_TVAL_EL0 / CNTP_CTL_EL0 are accessible at EL1 (NS-EL1, no EL2 here).
    unsafe {
        asm!("msr cntp_tval_el0, {v}", v = in(reg) TIMER_SLICE, options(nomem, nostack));
        asm!("msr cntp_ctl_el0, {v}", v = in(reg) 1u64, options(nomem, nostack));
        // ENABLE, IMASK=0
    }
}

/// Wait a slice at most for a sleeping program (ADR-287). IRQs stay masked: `wfi` still ends on a
/// pending interrupt, and arming the timer again afterwards withdraws it, so it cannot end the next
/// program's slice before it starts. Where the timer's line is not enabled at the distributor the
/// processor spins, since nothing would end the halt.
fn wait_for_sleeper() {
    // SAFETY: GICD is Device-mapped MMIO at a fixed address; reading ISENABLER0 has no effect.
    let enabled = unsafe {
        core::ptr::read_volatile(
            (GICD_BASE + GICD_ISENABLER + (TIMER_INTID as usize / 32) * 4) as *const u32,
        )
    };
    if enabled & (1 << (TIMER_INTID % 32)) == 0 {
        core::hint::spin_loop();
        return;
    }
    timer_arm();
    // SAFETY: a hint with no memory effects.
    unsafe { asm!("wfi", options(nomem, nostack, preserves_flags)) };
    timer_arm();
}

/// Disable the EL1 physical timer.
fn timer_disable() {
    // SAFETY: CNTP_CTL_EL0 is accessible at EL1.
    unsafe { asm!("msr cntp_ctl_el0, {v}", v = in(reg) 0u64, options(nomem, nostack)) };
}

/// IRQ dispatch (from vector 0x480). Acknowledge the interrupt, RE-ARM the timer BEFORE EOI (the
/// timer condition is level-triggered — EOI without a fresh deadline re-asserts instantly → storm),
/// then mark the running task preempted so the scheduler round-robins to the next one.
#[no_mangle]
pub extern "C" fn el0_irq() {
    let iar = gicc_r32(GICC_IAR) & 0x3FF;
    if iar == SPURIOUS {
        return; // spurious read — no EOI, just resume
    }
    // A typed byte is not the program's slice ending on its budget (ADR-293).
    if crate::conirq::on_user_irq(iar) {
        gicc_w32(GICC_EOIR, iar);
        return;
    }
    timer_arm(); // re-arm FIRST (level-triggered), before EOI
    gicc_w32(GICC_EOIR, iar);

    // ADR-167 — the resident governor stands its watch on this real timer interrupt. A ring-3
    // task was running when it fired, so the slice just closed was genuinely BUSY; saying so is
    // what makes the governor's demand a measurement rather than an assumption. Both calls are
    // no-ops until the watch is commissioned, and neither ever waits on the watch lock — a
    // handler that spun for a lock held by the code it interrupted would deadlock the core.
    let slice = TIMER_IRQS.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    kernel_core::lethed::resident::account(0, 1, 0);
    kernel_core::lethed::resident::on_timer_tick(slice, THERMAL_STANDIN_MC);
    // SAFETY: single-threaded; only the running task's IRQ writes this, read by the scheduler.
    unsafe {
        let s = &mut *addr_of_mut!(SCHED);
        s.preempted = true;
    }
}

/// Point `VBAR_EL1` at our vector table so an EL0 `svc`/fault traps to `el0_sync_entry`. The
/// benchmark also does this later; setting it twice is harmless (idempotent).
fn install_vectors() {
    // SAFETY: `exc_vectors` is a valid, 2 KiB-aligned in-image vector table; writing VBAR_EL1
    // + `isb` is the architected way to install it at EL1.
    unsafe {
        let addr = addr_of!(exc_vectors) as u64;
        asm!("msr vbar_el1, {a}", "isb", a = in(reg) addr, options(nostack));
    }
}

/// Clean the data cache to PoU then invalidate the instruction cache over `[addr, addr+len)`,
/// so instructions freshly written into a code frame are actually fetched. Line stride 64 B
/// (QEMU 'virt'); harmless if caches are disabled.
///
/// SAFETY: `addr..addr+len` is inside an identity-mapped, kernel-writable RAM frame.
unsafe fn sync_icache(addr: usize, len: usize) {
    let end = addr + len;
    let mut p = addr & !63;
    while p < end {
        asm!("dc cvau, {a}", a = in(reg) p, options(nostack));
        p += 64;
    }
    asm!("dsb ish", options(nostack));
    let mut p = addr & !63;
    while p < end {
        asm!("ic ivau, {a}", a = in(reg) p, options(nostack));
        p += 64;
    }
    asm!("dsb ish", "isb", options(nostack));
}

/// Map a fresh frame at `va` as EL0-executable code, writing `code` (aarch64 machine words) into
/// it first. Returns the backing frame (caller unmaps+frees).
fn map_user_code(root: usize, va: usize, code: &[u32]) -> Option<frames::PhysFrame> {
    let f = frames::alloc_zeroed_as(Owner::USER)?;
    let pa = f.addr();
    // SAFETY: `pa` is a fresh, identity-mapped, kernel-writable frame; `code` ≤ one page.
    unsafe {
        for (i, w) in code.iter().enumerate() {
            core::ptr::write_volatile((pa + i * 4) as *mut u32, *w);
        }
        sync_icache(pa, code.len() * 4);
    }
    if !vm::map_page(root, va, pa, vm::USER_CODE) {
        frames::free_as(f, Owner::USER);
        return None;
    }
    Some(f)
}

/// Map a fresh EL0 data/stack frame at `va`.
fn map_user_stack(root: usize, va: usize) -> Option<frames::PhysFrame> {
    let f = frames::alloc_zeroed_as(Owner::USER)?;
    if !vm::map_page(root, va, f.addr(), vm::USER_DATA) {
        frames::free_as(f, Owner::USER);
        return None;
    }
    Some(f)
}

/// Tear down a mapped user page and reclaim its frame.
fn drop_user_page(root: usize, va: usize, f: frames::PhysFrame) {
    vm::unmap_page(root, va);
    frames::free_as(f, Owner::USER);
}

/// Run a one-shot EL0 excursion in the current address space: build a fresh-task frame and resume
/// it. Results land in `CURRENT`; the task is never resumed (it traps once, we return).
fn run_one_shot(entry: usize, sp: usize, x0: u64, x8: u64) {
    let mut f = TrapFrame::new_entry(entry, sp, x0, x8);
    // SAFETY: the frame lives for the call; `resume_frame` restores it, runs EL0, and the trap
    // handler resumes us. No other excursion is in flight.
    unsafe { resume_frame(&mut f as *mut TrapFrame) };
}

/// Machine code for a leaf EL0 stub that issues one syscall then parks: `svc #0 ; b .`
/// (the syscall number/arg arrive in x8/x0, primed by the frame).
const STUB_SYSCALL: [u32; 2] = [0xD400_0001, 0x1400_0000];
/// EL0 stub that reads the address handed to it in x0, then parks: `ldr x1,[x0] ; b .`
const STUB_READ_X0: [u32; 2] = [0xF940_0001, 0x1400_0000];
/// EL0 stub that reads x0, then issues a syscall, then parks: `ldr x1,[x0] ; svc #0 ; b .`.
/// If the read faults the `svc` is never reached — a successful syscall is positive proof the
/// read landed (used for the cross-process A case).
const STUB_READ_THEN_SYSCALL: [u32; 3] = [0xF940_0001, 0xD400_0001, 0x1400_0000];
/// EL0 receiver stub for blocking IPC: issue the primed syscall (x8 = SYS_RECV), then EXIT carrying
/// whatever landed in x0 as the exit arg — so the kernel-delivered received body is reported back
/// through `sched_report`. `svc #0 ; movz x8,#3 (SYS_EXIT) ; svc #0 ; b .`. On an empty endpoint the
/// first `svc` blocks; when the sender wakes it the kernel writes the body into x0 and resumes here
/// at the `movz`, so the EXIT reports the received body.
const STUB_RECV_THEN_EXIT: [u32; 4] = [0xD400_0001, 0xD280_0068, 0xD400_0001, 0x1400_0000];
/// EL0 process-info stub: query counters, then exit carrying the returned x0 value.
const STUB_PROCESS_INFO_THEN_EXIT: [u32; 5] = [
    0xD280_00E8,
    0xD400_0001,
    0xD280_0068,
    0xD400_0001,
    0x1400_0000,
];

/// Run one EL0 syscall excursion. `grant` decides whether the process holds the `event.emit`
/// capability. Returns `(authorized, event_count_after)`.
fn run_syscall(grant: bool) -> (bool, usize) {
    let mut engine = CapEngine::new(0xA5A5, 1000);
    let mut caps = Vec::new();
    if grant {
        caps.push(engine.mint("el0-process", "event.emit", Scope::All, Constraints::none()));
    }
    let root = vm::active_root();
    // SAFETY: single-threaded; install the trial the handler reads this excursion.
    unsafe {
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine,
            store: Store::new(),
            caps,
            action: "event.emit",
            armed: false,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
    }
    let code = match map_user_code(root, USER_CODE_VA, &STUB_SYSCALL) {
        Some(f) => f,
        None => return (false, usize::MAX),
    };
    let stack = match map_user_stack(root, USER_STACK_VA) {
        Some(f) => f,
        None => {
            drop_user_page(root, USER_CODE_VA, code);
            return (false, usize::MAX);
        }
    };
    run_one_shot(USER_CODE_VA, USER_STACK_TOP, 0, SYS_EMIT);
    drop_user_page(root, USER_STACK_VA, stack);
    drop_user_page(root, USER_CODE_VA, code);
    // SAFETY: excursion complete; take the trial.
    let t = unsafe { (*addr_of_mut!(CURRENT)).take() }.expect("trial present");
    (t.allowed, t.store.event_count())
}

/// Run one read-only process-info syscall. `grant` controls `process.inspect`; the return value is
/// forwarded through `SYS_EXIT`, proving the service response crossed the real EL0 boundary.
fn run_process_info(grant: bool) -> (u64, bool) {
    let root = vm::active_root();
    let mut engine = CapEngine::new(0xA5A5, 1000);
    let mut caps = Vec::new();
    if grant {
        caps.push(engine.mint(
            "el0-process",
            "process.inspect",
            Scope::All,
            Constraints::none(),
        ));
    }
    unsafe {
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine,
            store: Store::new(),
            caps,
            action: "process.inspect",
            armed: false,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
        *addr_of_mut!(PROCESS_INFO_RESULT) = u64::MAX;
        (*addr_of_mut!(SCHED)).last_magic = 0;
        (*addr_of_mut!(SCHED)).exited = false;
    }
    let code = match map_user_code(root, USER_CODE_VA, &STUB_PROCESS_INFO_THEN_EXIT) {
        Some(f) => f,
        None => return (u64::MAX, false),
    };
    let stack = match map_user_stack(root, USER_STACK_VA) {
        Some(f) => f,
        None => {
            drop_user_page(root, USER_CODE_VA, code);
            return (u64::MAX, false);
        }
    };
    run_one_shot(USER_CODE_VA, USER_STACK_TOP, 0, SYS_PROCESS_INFO);
    drop_user_page(root, USER_STACK_VA, stack);
    drop_user_page(root, USER_CODE_VA, code);
    let trial = unsafe { (*addr_of_mut!(CURRENT)).take() }.expect("process-info trial present");
    (unsafe { *addr_of!(PROCESS_INFO_RESULT) }, trial.allowed)
}

/// Run the isolation excursion: hand the EL0 stub a kernel-only address and prove it cannot read
/// it — the access must fault and be contained. Returns `(isolation_held, fault_va)`.
fn run_isolation() -> (bool, usize) {
    let root = vm::active_root();
    let kernel_va = addr_of!(KERNEL_CTX) as u64; // kernel .bss, AP = EL1-only
                                                 // SAFETY: single-threaded; arm the isolation test so the abort handler treats the fault as
                                                 // expected rather than fatal.
    unsafe {
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine: CapEngine::new(0xA5A5, 1000),
            store: Store::new(),
            caps: Vec::new(),
            action: "event.emit",
            armed: true,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
    }
    let code = match map_user_code(root, USER_CODE_VA, &STUB_READ_X0) {
        Some(f) => f,
        None => return (false, 0),
    };
    let stack = match map_user_stack(root, USER_STACK_VA) {
        Some(f) => f,
        None => {
            drop_user_page(root, USER_CODE_VA, code);
            return (false, 0);
        }
    };
    run_one_shot(USER_CODE_VA, USER_STACK_TOP, kernel_va, 0);
    drop_user_page(root, USER_STACK_VA, stack);
    drop_user_page(root, USER_CODE_VA, code);
    let t = unsafe { (*addr_of_mut!(CURRENT)).take() }.expect("trial present");
    (t.isolation_held, t.fault_va)
}

/// Run one EL0 process under a *dedicated* address-space root (switch `TTBR0` around the
/// excursion, restore `root_main` after). `armed` marks whether an EL0 fault is expected.
/// Returns the taken `Trial`. Precondition: `root` replicates the kernel identity map.
fn run_in_space(
    root: usize,
    root_main: usize,
    x0val: u64,
    x8val: u64,
    engine: CapEngine,
    caps: Vec<CapToken>,
    armed: bool,
) -> Trial {
    // SAFETY: single-threaded; install the trial the handler reads this excursion.
    unsafe {
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine,
            store: Store::new(),
            caps,
            action: "event.emit",
            armed,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
    }
    let mut f = TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, x0val, x8val);
    // SAFETY: `root` identity-maps the running kernel (build_identity), so switching TTBR0
    // mid-execution is safe; restored to root_main immediately after the excursion.
    unsafe {
        vm::switch_address_space(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    // SAFETY: excursion complete, no other access to CURRENT exists.
    unsafe { (*addr_of_mut!(CURRENT)).take() }.expect("trial present")
}

/// Kill one genuinely faulting EL0 task, reclaim its private pages and address space, then return
/// its supervisor id. This proves fault containment plus teardown before another task is admitted.
fn run_unexpected_fault() -> u64 {
    let root_main = vm::active_root();
    let root = match vm::build_identity() {
        Some(root) => root,
        None => return 0,
    };
    let code = match map_user_code(root, USER_CODE_VA, &STUB_READ_X0) {
        Some(frame) => frame,
        None => {
            vm::destroy_space(root);
            return 0;
        }
    };
    let stack = match map_user_stack(root, USER_STACK_VA) {
        Some(frame) => frame,
        None => {
            drop_user_page(root, USER_CODE_VA, code);
            vm::destroy_space(root);
            return 0;
        }
    };
    let fault_va = addr_of!(KERNEL_CTX) as u64;
    unsafe { *addr_of_mut!(CURRENT_TASK) += 1 };
    let id = unsafe { *addr_of!(CURRENT_TASK) };
    let _trial = run_in_space(
        root,
        root_main,
        fault_va,
        0,
        CapEngine::new(0xBADC_0001, 1000),
        Vec::new(),
        false,
    );
    drop_user_page(root, USER_STACK_VA, stack);
    drop_user_page(root, USER_CODE_VA, code);
    vm::destroy_space(root);
    id
}

/// Prove **per-process address-space isolation**: two EL0 processes in separate TTBR0 spaces,
/// where a page private to process A is unreachable from process B — even at the *same* virtual
/// address. Returns `(a_reached_own_page, b_isolated, b_fault_va)`.
fn run_cross_process_isolation() -> (bool, bool, usize) {
    let root_main = vm::active_root();
    let root_a = match vm::build_identity() {
        Some(r) => r,
        None => return (false, false, 0),
    };
    let root_b = match vm::build_identity() {
        Some(r) => r,
        None => return (false, false, 0),
    };
    // Process A's space: stub + stack + the private data page VA_P.
    let a_code = match map_user_code(root_a, USER_CODE_VA, &STUB_READ_THEN_SYSCALL) {
        Some(f) => f,
        None => return (false, false, 0),
    };
    let a_stack = match map_user_stack(root_a, USER_STACK_VA) {
        Some(f) => f,
        None => return (false, false, 0),
    };
    let a_data = match map_user_stack(root_a, VA_P) {
        Some(f) => f,
        None => return (false, false, 0),
    };
    // Process B's space: stub + stack only — VA_P deliberately left unmapped.
    let b_code = match map_user_code(root_b, USER_CODE_VA, &STUB_READ_THEN_SYSCALL) {
        Some(f) => f,
        None => return (false, false, 0),
    };
    let b_stack = match map_user_stack(root_b, USER_STACK_VA) {
        Some(f) => f,
        None => return (false, false, 0),
    };

    // A reads its own VA_P (mapped) then makes an authorized syscall -> allowed proves both.
    let mut a_engine = CapEngine::new(0xA5A5, 1000);
    let a_caps =
        alloc::vec![a_engine.mint("process-a", "event.emit", Scope::All, Constraints::none())];
    let a = run_in_space(
        root_a,
        root_main,
        VA_P as u64,
        SYS_EMIT,
        a_engine,
        a_caps,
        false,
    );
    // B reads the SAME VA_P (unmapped in its space) -> armed translation fault, contained.
    let b = run_in_space(
        root_b,
        root_main,
        VA_P as u64,
        0,
        CapEngine::new(0xA5A5, 1000),
        Vec::new(),
        true,
    );

    // Reclaim leaf frames (the two identity page-table trees are an intentional, bounded,
    // one-time boot-test leak — the pool has ~30k frames and this runs once).
    drop_user_page(root_a, VA_P, a_data);
    drop_user_page(root_a, USER_STACK_VA, a_stack);
    drop_user_page(root_a, USER_CODE_VA, a_code);
    drop_user_page(root_b, USER_STACK_VA, b_stack);
    drop_user_page(root_b, USER_CODE_VA, b_code);

    (a.allowed, b.isolation_held, b.fault_va)
}

// ---------------------------------------------------------------------------
// Capability-secure kernel IPC (architecture gap register, Issue 2). Two EL0 processes in SEPARATE
// address spaces exchange a message through a kernel endpoint — the message crosses the boundary
// only via the kernel, authorized by the SAME `CapEngine`, never through shared user memory.
// ---------------------------------------------------------------------------

/// Run one endpoint excursion in address space `root`: an EL0 process with (optionally) an `action`
/// capability issues `x8`(syscall)/`x0`(arg) and traps once. Returns whether the syscall was
/// authorized. Precondition: `root` already maps the syscall stub + stack at the user VAs.
fn run_endpoint_excursion(
    root: usize,
    root_main: usize,
    action: &'static str,
    grant: bool,
    x0: u64,
    x8: u64,
) -> bool {
    let mut engine = CapEngine::new(0xA5A5, 1000);
    let mut caps = Vec::new();
    if grant {
        caps.push(engine.mint("ipc-process", action, Scope::All, Constraints::none()));
    }
    // SAFETY: single-threaded; install the trial the handler reads for this excursion.
    unsafe {
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine,
            store: Store::new(),
            caps,
            action,
            armed: false,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
    }
    let mut f = TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, x0, x8);
    // SAFETY: `root` identity-maps the running kernel; switch into it, run the EL0 excursion until
    // it traps, restore the caller's space. The frame lives in kernel RAM (identity-mapped in root).
    unsafe {
        vm::switch_address_space(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    let t = unsafe { (*addr_of_mut!(CURRENT)).take() }.expect("trial present");
    t.allowed
}

/// Prove **capability-secure kernel IPC**: a message sent by one EL0 process is delivered to another
/// EL0 process in a DIFFERENT address space, through the kernel endpoint, only when both hold the
/// authorizing capability. Returns `(delivered_across_spaces, uncapable_send_denied,
/// uncapable_recv_denied)`.
fn run_ipc() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let root_a = match vm::build_identity() {
        Some(r) => r,
        None => return (false, false, false),
    };
    let root_b = match vm::build_identity() {
        Some(r) => r,
        None => return (false, false, false),
    };
    // Sender (A) and receiver (B) each get the syscall stub + a stack in their OWN space.
    let a_code = map_user_code(root_a, USER_CODE_VA, &STUB_SYSCALL);
    let a_stack = map_user_stack(root_a, USER_STACK_VA);
    let b_code = map_user_code(root_b, USER_CODE_VA, &STUB_SYSCALL);
    let b_stack = map_user_stack(root_b, USER_STACK_VA);
    if a_code.is_none() || a_stack.is_none() || b_code.is_none() || b_stack.is_none() {
        if let Some(f) = a_stack {
            drop_user_page(root_a, USER_STACK_VA, f);
        }
        if let Some(f) = a_code {
            drop_user_page(root_a, USER_CODE_VA, f);
        }
        if let Some(f) = b_stack {
            drop_user_page(root_b, USER_STACK_VA, f);
        }
        if let Some(f) = b_code {
            drop_user_page(root_b, USER_CODE_VA, f);
        }
        return (false, false, false);
    }

    let body: u64 = 0xC0FF_EE42;

    // 1 — capability-secure delivery: capable sender deposits, capable receiver drains, and the body
    // survives the trip through the kernel between two genuinely distinct address spaces.
    // SAFETY: single-threaded reset of the endpoint before the exchange.
    unsafe {
        *addr_of_mut!(ENDPOINT) = None;
        *addr_of_mut!(IPC_RECEIVED) = 0;
    }
    let send_ok = run_endpoint_excursion(root_a, root_main, "ipc.send", true, body, SYS_SEND);
    let recv_ok = run_endpoint_excursion(root_b, root_main, "ipc.recv", true, 0, SYS_RECV);
    let received = unsafe { *addr_of!(IPC_RECEIVED) };
    let spaces_distinct = root_a != root_b && root_a != root_main && root_b != root_main;
    let delivered = send_ok && recv_ok && received == body && spaces_distinct;

    // 2 — an EL0 process WITHOUT `ipc.send` cannot post to the endpoint (fail-closed, slot untouched).
    // SAFETY: single-threaded reset.
    unsafe { *addr_of_mut!(ENDPOINT) = None };
    let bad_send = run_endpoint_excursion(root_a, root_main, "ipc.send", false, body, SYS_SEND);
    let send_denied = !bad_send && unsafe { (*addr_of!(ENDPOINT)).is_none() };

    // 3 — an EL0 process WITHOUT `ipc.recv` cannot drain a queued message (fail-closed, slot intact).
    // SAFETY: single-threaded seed of a queued message.
    unsafe { *addr_of_mut!(ENDPOINT) = Some(body) };
    let bad_recv = run_endpoint_excursion(root_b, root_main, "ipc.recv", false, 0, SYS_RECV);
    let recv_denied = !bad_recv && unsafe { (*addr_of!(ENDPOINT)).is_some() };

    // SAFETY: excursions complete; reclaim the leaf pages (the table trees are the same intentional
    // bounded one-time boot-test leak the other multi-space tests take).
    drop_user_page(root_a, USER_STACK_VA, a_stack.expect("mapped"));
    drop_user_page(root_a, USER_CODE_VA, a_code.expect("mapped"));
    drop_user_page(root_b, USER_STACK_VA, b_stack.expect("mapped"));
    drop_user_page(root_b, USER_CODE_VA, b_code.expect("mapped"));

    (delivered, send_denied, recv_denied)
}

/// IPC across address spaces, TIMED (ADR-179): the aarch64 twin of the x86-64 benchmark. One round
/// trip is A sends, B receives, B sends the reply, A receives: four EL0 entries, four `svc` traps,
/// eight TTBR0 switches - more crossing than a Linux pipe ping-pong, so the comparison errs against
/// this kernel. One Trial serves every excursion and SEND/RECV authorize on the Allow arm, which
/// builds nothing: the heap must not move across the timed loop.
///
/// Returns `(every_body_crossed_intact, nanoseconds_per_round_trip, heap_bytes_grown)`.
pub fn run_ipc_pingpong(n: u64) -> (bool, u64, isize) {
    use crate::hal::{ActiveHal, Hal};
    let root_main = vm::active_root();
    let (Some(root_a), Some(root_b)) = vm::build_identity_pair() else {
        return (false, 0, 0);
    };
    let a_code = map_user_code(root_a, USER_CODE_VA, &STUB_SYSCALL);
    let a_stack = map_user_stack(root_a, USER_STACK_VA);
    let b_code = map_user_code(root_b, USER_CODE_VA, &STUB_SYSCALL);
    let b_stack = map_user_stack(root_b, USER_STACK_VA);
    let mapped = a_code.is_some() && a_stack.is_some() && b_code.is_some() && b_stack.is_some();
    let mut ok = mapped;
    let mut ns = 0u64;
    let mut grown = 0isize;
    if mapped {
        let mut engine = CapEngine::new(0x1BC0, 1000);
        let caps =
            alloc::vec![engine.mint("ipc-bench", "ipc.msg", Scope::All, Constraints::none())];
        // SAFETY: single-threaded suite; install the one trial every excursion's handler reads.
        unsafe {
            *addr_of_mut!(CURRENT) = Some(Trial {
                engine,
                store: Store::new(),
                caps,
                action: "ipc.msg",
                armed: false,
                allowed: false,
                isolation_held: false,
                fault_va: 0,
            });
            *addr_of_mut!(ENDPOINT) = None;
            *addr_of_mut!(IPC_BLOCK_MODE) = false;
        }
        let trip = |root: usize, x0: u64, x8: u64| {
            let mut f = TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, x0, x8);
            // SAFETY: `root` identity-maps the running kernel; one EL0 syscall, then back.
            unsafe {
                vm::switch_address_space(root);
                resume_frame(&mut f as *mut TrapFrame);
                vm::switch_address_space(root_main);
            }
        };
        let round = |i: u64| -> bool {
            trip(root_a, i, SYS_SEND);
            trip(root_b, 0, SYS_RECV);
            let got = unsafe { *addr_of!(IPC_RECEIVED) };
            trip(root_b, got ^ 0xA5A5_A5A5, SYS_SEND);
            trip(root_a, 0, SYS_RECV);
            got == i && unsafe { *addr_of!(IPC_RECEIVED) } == i ^ 0xA5A5_A5A5
        };
        ok &= round(0); // warm-up outside the meter
        let heap0 = crate::heap::used_bytes();
        let t0 = ActiveHal::timer_ticks();
        for i in 1..=n {
            ok &= round(i);
        }
        let ticks = ActiveHal::timer_ticks().wrapping_sub(t0);
        grown = crate::heap::used_bytes() as isize - heap0 as isize;
        ns = ActiveHal::ticks_to_ns(ticks) / n.max(1);
        // SAFETY: excursions complete; retire the trial.
        unsafe { *addr_of_mut!(CURRENT) = None };
    }
    for (root, va, f) in [
        (root_a, USER_STACK_VA, a_stack),
        (root_a, USER_CODE_VA, a_code),
        (root_b, USER_STACK_VA, b_stack),
        (root_b, USER_CODE_VA, b_code),
    ] {
        if let Some(f) = f {
            drop_user_page(root, va, f);
        }
    }
    (ok, ns, grown)
}

// ---------------------------------------------------------------------------
// Cooperative multitasking: two EL0 tasks context-switch via yield under a round-robin scheduler.
// ---------------------------------------------------------------------------

// Scheduler tasks share the SAME user VAs (`USER_CODE_VA`/`USER_STACK_VA`) but live in SEPARATE
// address spaces — so the per-slice TTBR0 switch is the ONLY thing routing that VA to the right
// task's code. Timer-driven preemption is the follow-on.

/// EL0 task stub for a given 16-bit `magic`: set `x19 = magic` once, then yield three times and
/// exit — replaying `magic` in `x0` (the syscall arg) before every `svc`. Because `x19` and `x8`
/// are only ever set at the top yet survive across yields, a task that keeps presenting its own
/// magic proves the WHOLE register file is saved/restored on each context switch.
///
/// `mov x19,#M ; (mov x0,x19 ; svc)×3 with x8=YIELD ; mov x8,#EXIT ; mov x0,x19 ; svc ; b .`
fn stub_for(magic: u64) -> [u32; 12] {
    let m = (magic & 0xFFFF) as u32;
    [
        0xD280_0013 | (m << 5), // movz x19, #magic
        0xAA13_03E0,            // mov  x0, x19
        0xD280_0048,            // movz x8, #2  (SYS_YIELD)
        0xD400_0001,            // svc  #0      (yield 1)
        0xAA13_03E0,            // mov  x0, x19
        0xD400_0001,            // svc  #0      (yield 2, x8 still YIELD)
        0xAA13_03E0,            // mov  x0, x19
        0xD400_0001,            // svc  #0      (yield 3)
        0xAA13_03E0,            // mov  x0, x19
        0xD280_0068,            // movz x8, #3  (SYS_EXIT)
        0xD400_0001,            // svc  #0      (exit)
        0x1400_0000,            // b .          (never reached)
    ]
}

/// Unmap+free each task's mapped leaf pages in its own root. (The identity page-table trees are an
/// intentional, bounded, one-time boot-test leak — the pool has ~30k frames, this runs once.)
fn cleanup_tasks(
    roots: &[usize; NTASK],
    code: &mut [Option<frames::PhysFrame>; NTASK],
    stack: &mut [Option<frames::PhysFrame>; NTASK],
) {
    for i in 0..NTASK {
        if let Some(f) = stack[i].take() {
            drop_user_page(roots[i], USER_STACK_VA, f);
        }
        if let Some(f) = code[i].take() {
            drop_user_page(roots[i], USER_CODE_VA, f);
        }
        // The page tables go back too: the console's `tasks` runs this again and again (ADR-199).
        if roots[i] != 0 {
            vm::destroy_space(roots[i]);
        }
    }
}

/// Run the round-robin scheduler over two cooperative EL0 tasks, EACH IN ITS OWN ADDRESS SPACE.
/// Returns `(round_robin_and_both_exited, every_slice_presented_its_own_magic, spaces_distinct)`.
fn run_scheduler() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let magics: [u64; NTASK] = [0xA1A1, 0xB2B2];
    let mut roots = [0usize; NTASK];
    let mut code: [Option<frames::PhysFrame>; NTASK] = [None, None];
    let mut stack: [Option<frames::PhysFrame>; NTASK] = [None, None];
    // Each task gets its own TTBR0 root; both use the SAME user VAs (isolated only by the space).
    for i in 0..NTASK {
        roots[i] = match vm::build_identity() {
            Some(r) => r,
            None => {
                cleanup_tasks(&roots, &mut code, &mut stack);
                return (false, false, false);
            }
        };
        code[i] = map_user_code(roots[i], USER_CODE_VA, &stub_for(magics[i]));
        stack[i] = map_user_stack(roots[i], USER_STACK_VA);
        if code[i].is_none() || stack[i].is_none() {
            cleanup_tasks(&roots, &mut code, &mut stack);
            return (false, false, false);
        }
    }
    // SAFETY: single-threaded; init the TCBs before any resume. Same entry/stack VA for both —
    // the distinct roots are what make them separate address spaces.
    unsafe {
        let tcbs = &mut *addr_of_mut!(TCBS);
        for tcb in tcbs.iter_mut() {
            *tcb = Tcb {
                frame: TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, 0, 0),
                done: false,
            };
        }
    }

    // Scheduling POLICY driven by the shared arch-independent kernel_core::sched::RoundRobin
    // (REQ-KERN-005): the target no longer hand-rolls the rotation — it drives the SAME scheduler
    // proved on the host and performs only the context-switch MECHANISM (resume_frame +
    // address-space switch) behind the TaskContext seam. `schedule_next` decides which task runs; a
    // yielded task stays Running and is rotated to the tail on the next call; an exited task is
    // `finish`ed and leaves the rotation. This reproduces the exact A,B,A,B,A,B,A,B sequence the
    // bespoke loop did (proved by the assertions below), now from one source of truth.
    let mut policy = RoundRobin::new();
    for i in 0..NTASK {
        policy.spawn(TaskId(i as u64));
    }
    let mut order: Vec<(usize, u64)> = Vec::new();
    while let Some(TaskId(id)) = policy.schedule_next() {
        let slot = id as usize;
        sched_report(0, false); // reset for this slice
                                // SAFETY: roots[slot] identity-maps the kernel; switch into the task's space, resume it
                                // until it yields/exits, then restore the scheduler's space. The frame lives in the static
                                // TCB (kernel data, identity-mapped in every root), so the entry-time save works pre-switch.
        unsafe {
            vm::switch_address_space(roots[slot]);
            resume_frame(&mut (*addr_of_mut!(TCBS))[slot].frame as *mut TrapFrame);
            vm::switch_address_space(root_main);
        }
        let (mag, exited) = unsafe {
            let s = &*addr_of!(SCHED);
            (s.last_magic, s.exited)
        };
        order.push((slot, mag));
        if exited {
            // SAFETY: single-threaded write of run state.
            unsafe { (*addr_of_mut!(TCBS))[slot].done = true };
            policy.finish(TaskId(id)); // leaves the rotation; schedule_next ends when none remain
        }
        if order.len() > 4 * NTASK {
            break; // safety bound — a correct run is exactly 2*NTASK*... (8) slices
        }
    }

    cleanup_tasks(&roots, &mut code, &mut stack);

    // Expected: 4 slices per task (3 yields + 1 exit), strictly alternating A,B,A,B,A,B,A,B.
    let expected_slots = [0usize, 1, 0, 1, 0, 1, 0, 1];
    let order_ok = order.len() == 8
        && order
            .iter()
            .zip(expected_slots.iter())
            .all(|((slot, _), exp)| slot == exp);
    let both_done = unsafe {
        let t = &*addr_of!(TCBS);
        t[0].done && t[1].done
    };
    // Every slice must report the magic of the task that actually ran it — proof the full register
    // file (x19 magic + x8 syscall number) rode through each context switch intact. And because
    // both tasks share ONE code VA in DIFFERENT spaces, a correct magic each slice ALSO proves the
    // per-slice TTBR0 switch happened (else a task would execute the other's stub at that VA).
    let magic_ok = order.len() == 8 && order.iter().all(|(slot, mag)| *mag == magics[*slot]);
    let spaces_distinct = roots[0] != roots[1] && roots[0] != root_main && roots[1] != root_main;
    (order_ok && both_done, magic_ok, spaces_distinct)
}

/// The console's `tasks` (ADR-199): the same advised run the boot suite proves, started at the
/// operator's word, so the resident advisor is consulted during the machine's life and not only
/// during its boot.
///
/// IRQs stay masked for the whole run, as they are during the boot suite: the desktop's pump runs
/// off the timer interrupt and must not run while a task's address space is live, and the trap
/// return path leaves the mask set, so the prompt's own state is restored explicitly afterwards.
pub fn run_tasks_live() -> kernel_core::shell::TaskRun {
    let were_enabled = crate::heap::irq_save();
    let (all_exited, own_magic, advised) = run_advised_scheduler();
    crate::heap::irq_restore(were_enabled);
    kernel_core::shell::TaskRun {
        tasks: NTASK,
        all_exited,
        own_magic,
        advised,
    }
}

/// The window a program's ranges are checked against is exactly the pages it has, contiguous: the
/// check is sufficient only because the window IS the mapping (ADR-204, widened by ADR-210).
const PROGRAM_WINDOW: () =
    assert!(USER_STACK_VA == USER_CODE_VA + 0x1000 && USER_STACK_TOP == USER_CODE_VA + 0x2000);
/// A console-started program's own layout (ADR-211), independent of the boot suites' stubs: up to
/// [`PROGRAM_CODE_PAGES`] pages of code, then one stack page, then one writable data page, all
/// contiguous so one range check still covers a program's whole address space.
pub const PROGRAM_CODE_PAGES: u64 = 16;
const PROGRAM_STACK_VA: usize = USER_CODE_VA + PROGRAM_CODE_PAGES as usize * frames::FRAME_SIZE;
const PROGRAM_STACK_TOP: usize = PROGRAM_STACK_VA + frames::FRAME_SIZE;
const PROGRAM_DATA_VA: usize = PROGRAM_STACK_TOP;
/// Pages of writable data a program may declare above its stack (ADR-214).
pub const PROGRAM_DATA_PAGES: u64 = 16;

/// The running program's `console.output` grant (ADR-204); `None` whenever no `run` is in progress.
static mut PROGRAM_GRANT: Option<kernel_core::progout::Grant> = None;
/// The running program's pages (ADR-210): its data page exists only if it declared one.
static mut PROGRAM_WINDOW_NOW: kernel_core::progout::Window = kernel_core::progout::Window {
    code_va: USER_CODE_VA as u64,
    stack_va: PROGRAM_STACK_VA as u64,
    stack_top: PROGRAM_STACK_TOP as u64,
    data_top: PROGRAM_STACK_TOP as u64,
};
/// A `SYS_POLL_INPUT` the handler admitted, for the run loop to answer (ADR-216).
static mut PENDING_POLL: bool = false;
/// Pages a `SYS_BRK` the handler admitted asks for, for the run loop to map (ADR-230).
static mut PENDING_BRK: Option<usize> = None;
/// Nanoseconds a `SYS_SLEEP` asked for, for the run loop to record (ADR-287).
static mut PENDING_SLEEP: Option<u64> = None;
/// A `SYS_PRESENT` the handler admitted, for the run loop to serve (ADR-215).
static mut PENDING_PRESENT: Option<kernel_core::progout::PresentRequest> = None;
/// A `SYS_FS_READ` or `SYS_FS_WRITE` the handler admitted, for the run loop to serve (ADR-207,
/// ADR-286).
static mut PENDING_FS: Option<kernel_core::progout::FsRequest> = None;
/// What the running program has written (ADR-204).
static mut PROGRAM_OUT: kernel_core::progout::OutputSink = kernel_core::progout::OutputSink::new();

/// `hello`, built from Rust source in `userland/` for this CPU and checked in (ADR-205);
/// `scripts/check-userland.sh` requires it to be exactly what the source builds.
pub const USERLAND_HELLO: &[u8] = include_bytes!("../../userland/bin/aarch64/hello.elf");
/// `show`, from `userland/` (ADR-207): seeded, prints an object from the namespace.
pub const USERLAND_SHOW: &[u8] = include_bytes!("../../userland/bin/aarch64/show.elf");
/// `sort`, from `userland/` (ADR-286): rewrites the object its operator names.
pub const USERLAND_SORT: &[u8] = include_bytes!("../../userland/bin/aarch64/sort.elf");
/// `edit`, from `userland/` (ADR-320): a text editor in its own window.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_EDIT: &[u8] = include_bytes!("../../userland/bin/aarch64/edit.elf");
/// `dial` (ADR-301): one TCP conversation with the address its operator typed.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_DIAL: &[u8] = include_bytes!("../../userland/bin/aarch64/dial.elf");
/// The seeded server (ADR-309).
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_ECHOD: &[u8] = include_bytes!("../../userland/bin/aarch64/echod.elf");
/// `query`, from `userland/` (ADR-327): seeded, one datagram out and the answer in.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_QUERY: &[u8] = include_bytes!("../../userland/bin/aarch64/query.elf");
/// `tally` (ADR-292): counts the objects of the namespace and their bytes.
pub const USERLAND_TALLY: &[u8] = include_bytes!("../../userland/bin/aarch64/tally.elf");
/// `probe`, from `userland/` (ADR-207): the boot suite's probe of `SYS_FS_READ`; never seeded.
const USERLAND_PROBE: &[u8] = include_bytes!("../../userland/bin/aarch64/probe.elf");
/// `counter`, from `userland/` (ADR-210): seeded, a program with real mutable globals.
pub const USERLAND_COUNTER: &[u8] = include_bytes!("../../userland/bin/aarch64/counter.elf");
/// `big`, from `userland/` (ADR-211): three pages of code, so it runs only if the machine maps
/// every page the segment declares. Not seeded; the boot suite's.
const USERLAND_BIG: &[u8] = include_bytes!("../../userland/bin/aarch64/big.elf");
/// `wide`, from `userland/` (ADR-214): three pages of `.bss`, so it runs only if the machine maps,
/// zeroes and serves reads into every data page it declares. Not seeded; the boot suite's.
const USERLAND_WIDE: &[u8] = include_bytes!("../../userland/bin/aarch64/wide.elf");
/// `draw`, from `userland/` (ADR-215): seeded, a program with its own desktop window.
pub const USERLAND_DRAW: &[u8] = include_bytes!("../../userland/bin/aarch64/draw.elf");
/// `snake`, from `userland/` (ADR-222): seeded, a game in its own colour window.
pub const USERLAND_SNAKE: &[u8] = include_bytes!("../../userland/bin/aarch64/snake.elf");

/// The run storms (ADR-202's faulting runs, ADR-204's writes, ADR-207's reads) prove bounds under
/// load; like `kmain`'s storms (ADR-163) they run in the gate image only, so an interactive boot
/// pays for the contracts and not for them.
const STORMS: bool = !cfg!(feature = "interactive");

/// Timer slices a console-started program gets before it is abandoned (ADR-201, ADR-203).
const PROGRAM_SLICES: u32 = 64;
/// Returns to the kernel a program gets in all, syscalls included (ADR-204): what abandons a
/// program that traps forever without ever being preempted.
const PROGRAM_DISPATCHES: u32 = 65_536;
/// The boot suite's spinner budget: the same proof (preempted every slice, abandoned at the
/// budget) without spending 64 real slices of every boot on it.
const BOOT_SPIN_SLICES: u32 = 4;
/// The longest the boot suite gives a background sleeper to wake and end (ADR-287).
const BOOT_SLEEP_WAIT_NS: u64 = 30_000_000_000;

/// Where this target places a program: EL0 code at [`USER_CODE_VA`] (ADR-201).
pub const PROGRAM_TARGET: kernel_core::elf::Target = kernel_core::elf::Target {
    machine: kernel_core::elf::Machine::Aarch64,
    code_va: USER_CODE_VA as u64,
    code_pages: PROGRAM_CODE_PAGES,
    data_va: PROGRAM_DATA_VA as u64,
    data_pages: PROGRAM_DATA_PAGES,
};

/// The console's `run NAME` and `together` (ADR-201, ADR-212): each program one EL0 task in its own
/// address space, admitted through the resident advisor and dispatched by the priority scheduler,
/// under the same fence as [`run_tasks_live`]. Every frame they take is given back.
pub fn run_programs_live(
    set: &[(&kernel_core::elf::Placement, &[u8])],
    services: &mut dyn kernel_core::progout::ProgramServices,
) -> Option<Vec<kernel_core::shell::ProgramRun>> {
    let were_enabled = crate::heap::irq_save();
    let runs = run_programs(set, services, PROGRAM_SLICES);
    crate::heap::irq_restore(were_enabled);
    runs
}

/// Give back every page a program run mapped, and its address space (ADR-211).
fn free_program_pages(
    root: usize,
    vaddr: usize,
    code: &mut Vec<frames::PhysFrame>,
    stack: &mut Option<frames::PhysFrame>,
    data: &mut Vec<frames::PhysFrame>,
) {
    for (i, f) in core::mem::take(data).into_iter().enumerate() {
        drop_user_page(root, PROGRAM_DATA_VA + i * frames::FRAME_SIZE, f);
    }
    if let Some(f) = stack.take() {
        drop_user_page(root, PROGRAM_STACK_VA, f);
    }
    for (i, f) in core::mem::take(code).into_iter().enumerate() {
        drop_user_page(root, vaddr + i * frames::FRAME_SIZE, f);
    }
    vm::destroy_space(root);
}

fn run_program(
    program: &kernel_core::elf::Placement,
    args: &[u8],
    services: &mut dyn kernel_core::progout::ProgramServices,
    budget: u32,
) -> Option<kernel_core::shell::ProgramRun> {
    run_programs(&[(program, args)], services, budget).and_then(|mut runs| runs.pop())
}

/// One program of a set run together (ADR-212): the pages and address space it owns while the set
/// runs, and its share of the "program on the CPU" state (`TCBS[0]`'s frame, `PROGRAM_GRANT`,
/// `PROGRAM_OUT`, `PROGRAM_WINDOW_NOW`), which is swapped in for each of its slices and back out
/// after, so the trap handler serves whichever program is running without knowing there are others.
struct Slot {
    /// Where its code pages start, so they can be unmapped.
    vaddr: usize,
    root: usize,
    code: Vec<frames::PhysFrame>,
    stack: Option<frames::PhysFrame>,
    /// Its writable pages, from [`PROGRAM_DATA_VA`] up (ADR-210, ADR-214).
    data: Vec<frames::PhysFrame>,
    frame: TrapFrame,
    /// The supervisor's id for this program, so a fault is charged to it (ADR-202).
    task: u64,
    grant: Option<kernel_core::progout::Grant>,
    window: kernel_core::progout::Window,
    out: kernel_core::progout::OutputSink,
    run: kernel_core::shell::ProgramRun,
    nap: kernel_core::jobs::Nap,
}

impl Slot {
    /// Exchange this slot's state with the "program on the CPU" statics: once before its slice
    /// (the handler then serves it) and once after (the statics hold what they held before).
    ///
    /// SAFETY: single-threaded, IRQs masked at EL1; nothing else touches these statics meanwhile.
    unsafe fn swap_onto_cpu(&mut self) {
        core::ptr::swap(
            &mut self.frame,
            addr_of_mut!((*addr_of_mut!(TCBS))[0].frame),
        );
        core::ptr::swap(&mut self.grant, addr_of_mut!(PROGRAM_GRANT));
        core::ptr::swap(&mut self.out, addr_of_mut!(PROGRAM_OUT));
        core::ptr::swap(&mut self.window, addr_of_mut!(PROGRAM_WINDOW_NOW));
    }

    /// Frames it holds: code, stack and writable pages (ADR-238).
    fn pages(&self) -> u64 {
        (self.code.len() + self.data.len() + usize::from(self.stack.is_some())) as u64
    }

    /// The program's report, its output included, with every page it held given back.
    fn finish(mut self) -> kernel_core::shell::ProgramRun {
        // A window it drew into goes with it (ADR-215).
        #[cfg(feature = "interactive")]
        crate::desktop::close_app(self.task);
        let mut run = core::mem::take(&mut self.run);
        run.output = self.out.bytes().to_vec();
        run.dropped = self.out.dropped();
        self.free();
        run
    }

    fn free(mut self) {
        free_program_pages(
            self.root,
            self.vaddr,
            &mut self.code,
            &mut self.stack,
            &mut self.data,
        );
    }
}

/// Give a program its address space: code pages (ADR-211), stack page with its arguments at the
/// top (ADR-206), data page if declared (ADR-210), and an entry frame. `None` = it cannot be
/// placed; whatever was taken is given back.
fn place_program(program: &kernel_core::elf::Placement, args: &[u8]) -> Option<Slot> {
    if args.len() > kernel_core::elf::MAX_ARGS {
        return None;
    }
    // The segment as instruction words, zero-padded to a whole word.
    let words: Vec<u32> = program
        .code
        .chunks(4)
        .map(|c| {
            let mut w = [0u8; 4];
            w[..c.len()].copy_from_slice(c);
            u32::from_le_bytes(w)
        })
        .collect();
    let root = vm::build_identity()?;
    let mut code: Vec<frames::PhysFrame> = Vec::new();
    for (i, page) in words.chunks(frames::FRAME_SIZE / 4).enumerate() {
        match map_user_code(root, program.vaddr as usize + i * frames::FRAME_SIZE, page) {
            Some(f) => code.push(f),
            None => break,
        }
    }
    let code_ok = code.len() == words.len().div_ceil(frames::FRAME_SIZE / 4).max(1);
    let mut stack = map_user_stack(root, PROGRAM_STACK_VA);
    // The writable pages the program declared (ADR-210, ADR-214), contiguous above the stack,
    // zero past the bytes the image carries, so `.bss` starts zeroed.
    let pages = (program.data_memsz as usize).div_ceil(frames::FRAME_SIZE);
    let mut data: Vec<frames::PhysFrame> = Vec::with_capacity(pages);
    for i in 0..pages {
        let Some(f) = map_user_stack(root, PROGRAM_DATA_VA + i * frames::FRAME_SIZE) else {
            break;
        };
        let bytes = program
            .data
            .get(i * frames::FRAME_SIZE..)
            .map_or(&[][..], |rest| &rest[..rest.len().min(frames::FRAME_SIZE)]);
        // SAFETY: `f` is the zeroed page just mapped, identity-mapped and kernel-writable; `bytes`
        // is at most one page of the image's data.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), f.addr() as *mut u8, bytes.len()) };
        data.push(f);
    }
    let data_ok = data.len() == pages;
    let Some(st) = stack.filter(|_| code_ok && data_ok) else {
        free_program_pages(
            root,
            program.vaddr as usize,
            &mut code,
            &mut stack,
            &mut data,
        );
        return None;
    };
    // The arguments sit at the top of the stack page, 16-aligned, and the stack starts below them
    // (ADR-206); the program is entered with their address and length in x0 and x1.
    let args_at = (args.len() + 15) & !15;
    let args_va = PROGRAM_STACK_TOP - args_at;
    // SAFETY: `st` is the zeroed stack frame just allocated, identity-mapped and kernel-writable;
    // the copy stays inside its last `args_at` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            args.as_ptr(),
            (st.addr() + frames::FRAME_SIZE - args_at) as *mut u8,
            args.len(),
        )
    };
    let mut frame = TrapFrame::new_entry(program.entry as usize, args_va, args_va as u64, 0);
    // Preemptible (ADR-203): IRQs are open at EL0, so the timer ends a slice the program never
    // yields; the kernel side stays masked by the caller's fence.
    frame.spsr = SPSR_EL0T_IRQ;
    frame.regs[1] = args.len() as u64;
    // A fresh supervisor id per program, so a fault is charged to THIS program and its record can
    // be reaped (ADR-202). SAFETY: single-threaded; the run owns this counter while it runs.
    let task = unsafe {
        *addr_of_mut!(CURRENT_TASK) += 1;
        *addr_of!(CURRENT_TASK)
    };
    let data_top = (PROGRAM_DATA_VA + data.len() * frames::FRAME_SIZE) as u64;
    Some(Slot {
        vaddr: program.vaddr as usize,
        root,
        code,
        stack,
        data,
        frame,
        task,
        grant: Some(kernel_core::progout::Grant::new(task ^ 0xA11E_7A0A)),
        window: kernel_core::progout::Window {
            code_va: USER_CODE_VA as u64,
            stack_va: PROGRAM_STACK_VA as u64,
            stack_top: PROGRAM_STACK_TOP as u64,
            data_top,
        },
        out: kernel_core::progout::OutputSink::new(),
        run: kernel_core::shell::ProgramRun::default(),
        nap: kernel_core::jobs::Nap::default(),
    })
}

/// The machine's monotonic clock in nanoseconds: what a sleep is measured on (ADR-287).
fn now_ns() -> u64 {
    use crate::hal::{ActiveHal, Hal};
    ActiveHal::ticks_to_ns(ActiveHal::timer_ticks())
}

/// Give one program one turn on the CPU (ADR-212, ADR-213): its state onto the CPU, its address
/// space, resume until a timer slice or a syscall ends the turn, then back. Counts the slice,
/// serves a read it asked for, and says how it ended - `None` while it is still running.
fn run_slice(
    slot: &mut Slot,
    root_main: usize,
    services: &mut dyn kernel_core::progout::ProgramServices,
) -> Option<kernel_core::taskfeat::Outcome> {
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::Outcome;

    sched_report(0, false);
    slot.nap.wake_ns = 0;
    let dead_before = supervisor().terminated();
    // SAFETY: single-threaded; the slot's state goes onto the CPU for exactly this slice, and only
    // the timer's IRQ handler sets `preempted`, read after the slice. `CURRENT_TASK` is the
    // supervisor's high-water id between turns (every id is handed out by bumping it), so it is put
    // back after the turn and the next id handed out is never one a live program holds.
    let high = unsafe {
        (*addr_of_mut!(SCHED)).preempted = false;
        let high = *addr_of!(CURRENT_TASK);
        *addr_of_mut!(CURRENT_TASK) = slot.task;
        slot.swap_onto_cpu();
        // The slot's root identity-maps the kernel; switch into the program's space, resume it
        // until it yields or exits, then restore the console's space.
        vm::switch_address_space(slot.root);
        resume_frame(&mut (*addr_of_mut!(TCBS))[0].frame as *mut TrapFrame);
        vm::switch_address_space(root_main);
        slot.swap_onto_cpu();
        high
    };
    resident::observe_schedule();
    slot.run.slices = slot.run.slices.saturating_add(1);
    // SAFETY: single-threaded; the slice is over.
    let (preempted, status, exited) = unsafe {
        *addr_of_mut!(CURRENT_TASK) = high;
        let s = &*addr_of!(SCHED);
        (s.preempted, s.last_magic, s.exited)
    };
    if preempted {
        slot.run.preempted = slot.run.preempted.saturating_add(1);
    }
    if supervisor().terminated() != dead_before {
        // The supervisor terminated it for a fault: the slice was its last (ADR-202).
        // SAFETY: single-threaded; the run owns this id's record and gives it back here, and a
        // terminated program's request is never served.
        let reason = unsafe {
            *addr_of_mut!(PENDING_FS) = None;
            *addr_of_mut!(PENDING_PRESENT) = None;
            *addr_of_mut!(PENDING_POLL) = false;
            *addr_of_mut!(PENDING_BRK) = None;
            *addr_of_mut!(PENDING_SLEEP) = None;
            (*addr_of_mut!(SUPERVISOR)).reap(TaskId(slot.task))
        };
        slot.run.terminated = Some(reason.map_or("fault", |r| r.name()));
        return Some(Outcome::Failed);
    }
    if exited {
        slot.run.exited = true;
        slot.run.status = status;
        return Some(Outcome::Finished);
    }
    // An admitted read or write is served now, through THIS program's frames, and its result
    // lands in its saved x0 (ADR-207).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(req) = unsafe { (*addr_of_mut!(PENDING_FS)).take() } {
        if let (Some(c), Some(st)) = (slot.code.first().copied(), slot.stack) {
            // SAFETY: `c`, `st` and the data frames are this program's own identity-mapped frames,
            // one page each and distinct, untouched while it is off the CPU.
            let mut views: [&mut [u8]; kernel_core::progout::DATA_CEILING_PAGES] =
                core::array::from_fn(|i| match slot.data.get(i) {
                    Some(d) => unsafe {
                        core::slice::from_raw_parts_mut(d.addr() as *mut u8, frames::FRAME_SIZE)
                    },
                    None => &mut [],
                });
            // SAFETY: as above.
            slot.frame.regs[0] = unsafe {
                kernel_core::progout::serve_fs(
                    &req,
                    services,
                    core::slice::from_raw_parts(c.addr() as *const u8, frames::FRAME_SIZE),
                    core::slice::from_raw_parts_mut(st.addr() as *mut u8, frames::FRAME_SIZE),
                    &mut views[..slot.data.len()],
                )
            };
            // Nothing from the peer yet (ADR-301): it sleeps a little and asks again, on the
            // sleep budget, so a silent peer holds the console no longer than a sleeper.
            if kernel_core::progout::must_wait(&req, slot.frame.regs[0]) {
                slot.nap.sleep(now_ns(), kernel_core::progsock::POLL_NAP_NS);
            }
        }
    }
    // A frame the handler admitted is gathered from THIS program's data frames into its window,
    // and the verdict lands in its saved x0 (ADR-215).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(req) = unsafe { (*addr_of_mut!(PENDING_PRESENT)).take() } {
        slot.frame.regs[0] = if present_frame(slot, &req) {
            0
        } else {
            u64::MAX
        };
    }
    // An input poll is answered from the program's own window (ADR-216).
    // SAFETY: single-threaded; the program is off the CPU.
    if unsafe { core::mem::take(&mut *addr_of_mut!(PENDING_POLL)) } {
        #[cfg(feature = "interactive")]
        let event = crate::desktop::poll_app(slot.task);
        #[cfg(not(feature = "interactive"))]
        let event = u64::MAX;
        slot.frame.regs[0] = event;
    }
    // A sleep is recorded on THIS program's slot; whoever gives the turns holds them back until the
    // clock passes it (ADR-287).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(ns) = unsafe { (*addr_of_mut!(PENDING_SLEEP)).take() } {
        slot.nap.sleep(now_ns(), ns);
        slot.frame.regs[0] = 0;
    }
    // Growth is mapped into THIS program's space, zeroed, above what it holds (ADR-230).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(pages) = unsafe { (*addr_of_mut!(PENDING_BRK)).take() } {
        slot.frame.regs[0] = grow_data(slot, pages);
    }
    None
}

/// Map `pages` zeroed writable pages above a program's data and widen its window to them (ADR-230):
/// the new top, or `u64::MAX` with nothing kept when the frames run out.
fn grow_data(slot: &mut Slot, pages: usize) -> u64 {
    let held = slot.data.len();
    for i in held..held + pages {
        match map_user_stack(slot.root, PROGRAM_DATA_VA + i * frames::FRAME_SIZE) {
            Some(f) => slot.data.push(f),
            None => {
                for (j, f) in slot.data.drain(held..).enumerate() {
                    drop_user_page(
                        slot.root,
                        PROGRAM_DATA_VA + (held + j) * frames::FRAME_SIZE,
                        f,
                    );
                }
                return u64::MAX;
            }
        }
    }
    slot.window.data_top = (PROGRAM_DATA_VA + slot.data.len() * frames::FRAME_SIZE) as u64;
    slot.window.data_top
}

/// Show an admitted frame in the program's desktop window (ADR-215). `false` when there is no live
/// desktop, another program holds the window, or the operator closed it.
fn present_frame(slot: &Slot, req: &kernel_core::progout::PresentRequest) -> bool {
    // SAFETY: the data frames are this program's own identity-mapped frames, one page each,
    // untouched while it is off the CPU.
    let views: [&[u8]; kernel_core::progout::DATA_CEILING_PAGES] =
        core::array::from_fn(|i| match slot.data.get(i) {
            Some(d) => unsafe {
                core::slice::from_raw_parts(d.addr() as *const u8, frames::FRAME_SIZE)
            },
            None => &[],
        });
    let pages = &views[..slot.data.len()];
    #[cfg(feature = "interactive")]
    {
        crate::desktop::present_app(slot.task, req.spec(), &mut |out| {
            kernel_core::progout::gather_present(req, pages, out)
        })
    }
    #[cfg(not(feature = "interactive"))]
    {
        // No live desktop in a gate image: the frame is gathered (so a bad buffer still fails
        // the same way) and refused.
        let _ = (pages, req);
        false
    }
}

/// Run programs together (ADR-212): each placed in its own address space, each admitted through
/// the resident advisor as its own task, all dispatched by one priority scheduler so they take
/// turns - a timer slice or a syscall ends a turn - until each has exited, faulted or spent
/// `budget` timer slices. One report per program, in the order given; `None` if any cannot be
/// placed or admitted (nothing runs then, and every frame is given back).
fn run_programs(
    set: &[(&kernel_core::elf::Placement, &[u8])],
    services: &mut dyn kernel_core::progout::ProgramServices,
    budget: u32,
) -> Option<Vec<kernel_core::shell::ProgramRun>> {
    use crate::hal::{ActiveHal, Hal};
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::{JobId, Outcome, TaskSubmission, UserId};

    let root_main = vm::active_root();
    let mut slots: Vec<Slot> = Vec::with_capacity(set.len());
    for (program, args) in set {
        match place_program(program, args) {
            Some(slot) => slots.push(slot),
            None => {
                slots.into_iter().for_each(Slot::free);
                return None;
            }
        }
    }

    let mut policy = PriorityScheduler::default();
    let now_secs = ActiveHal::ticks_to_ns(ActiveHal::timer_ticks()) / 1_000_000_000;
    let _ = resident::observe_memory(kernel_core::mlsched::MemoryMeter {
        total_pages: frames::total_count() as u64,
        free_pages: frames::free_count() as u64,
    });
    for i in 0..slots.len() {
        let submission = TaskSubmission {
            sched_class: 2,
            priority: 5,
            cpu_millis: 500,
            memory_pages: 2,
            disk_pages: None,
            diff_machine: false,
            task_index: i as u32,
            job: JobId(2),
            user: UserId(0),
        };
        if resident::admit(
            &mut policy,
            TaskId(i as u64),
            Priority(5),
            now_secs,
            &submission,
        )
        .is_err()
        {
            slots.into_iter().for_each(Slot::free);
            return None;
        }
    }

    #[allow(clippy::let_unit_value)]
    let () = PROGRAM_WINDOW;
    // SAFETY: single-threaded; no read or frame is pending before any program has run.
    unsafe {
        *addr_of_mut!(PENDING_FS) = None;
        *addr_of_mut!(PENDING_PRESENT) = None;
        *addr_of_mut!(PENDING_POLL) = false;
        *addr_of_mut!(PENDING_BRK) = None;
        *addr_of_mut!(PENDING_SLEEP) = None;
    }
    // The GIC and the timer: the interactive console's own when it is live (this core's interface is on);
    // otherwise this run brings them up and puts them back down, as the preemption suite does.
    let own_gic = gicc_r32(GICC_CTLR) & 1 == 0;
    if own_gic {
        gic_init();
    }
    // A fresh deadline, so a tick already pending does not end the first slice before it starts.
    timer_arm();
    // The budget is timer slices; a syscall returns here without spending one, so a separate cap
    // bounds a program that does nothing but trap (ADR-204).
    let mut dispatched = 0u32;
    // A sleeper is out of the scheduler until it is due, and costs no dispatch and no budget
    // meanwhile (ADR-287).
    // The operator's Ctrl-C ends the whole run (ADR-293).
    let mut stopped = false;
    let attended = crate::conirq::watch_interrupt(true);
    while let Some(id) = kernel_core::jobs::next_awake(
        &mut policy,
        &mut slots,
        |s| &mut s.nap,
        now_ns,
        wait_for_sleeper,
        || {
            stopped |= crate::conirq::interrupt_typed();
            stopped
        },
    ) {
        dispatched = dispatched.saturating_add(1);
        let slot = &mut slots[id.0 as usize];
        slot.run.ended_at = dispatched;
        let ended = run_slice(slot, root_main, services);
        let turns = slot.run.preempted >= budget || slot.run.slices >= PROGRAM_DISPATCHES;
        let spent = slot.nap.abandoned(attended, turns);
        // Ended, or its budget spent (abandoned): the others keep their turns either way.
        if let Some(outcome) = ended.or(spent.then_some(Outcome::Evicted)) {
            // Nothing is waited for on a program that is over.
            slot.nap.wake_ns = 0;
            policy.finish(id);
            resident::observe_outcome(JobId(2), UserId(0), outcome);
        } else if slot.nap.wake_ns != 0 {
            policy.suspend(id);
        }
    }
    crate::conirq::watch_interrupt(false);
    if stopped {
        kernel_core::jobs::end_unfinished(&policy, &mut slots, |slot| {
            slot.run.terminated = Some(kernel_core::jobs::INTERRUPTED);
            resident::observe_outcome(JobId(2), UserId(0), Outcome::Evicted);
        });
    }
    // The live desktop is pumped from this same timer: left armed, its handler re-arms at its own
    // rate on the next tick. A GIC this run brought up goes back down, timer included.
    if own_gic {
        gic_teardown();
    }
    Some(slots.into_iter().map(Slot::finish).collect())
}

/// Programs left running in the background (ADR-213). Touched only by the console's thread with
/// IRQs masked at EL1.
static mut JOBS: kernel_core::jobs::Jobs<Slot> = kernel_core::jobs::Jobs::new();

/// `start NAME` (ADR-213): place the program and admit it through the resident advisor exactly as
/// `run` does, then leave it in [`JOBS`] for the console's idle loop to give turns to.
pub fn start_program_live(
    name: &str,
    program: &kernel_core::elf::Placement,
    args: &[u8],
) -> Result<u32, &'static str> {
    use crate::hal::{ActiveHal, Hal};
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::{JobId, TaskSubmission, UserId};

    let were_enabled = crate::heap::irq_save();
    let started = (|| {
        let slot = place_program(program, args)
            .ok_or("it cannot be placed: too many arguments or not enough free memory")?;
        let mut policy = PriorityScheduler::default();
        let _ = resident::observe_memory(kernel_core::mlsched::MemoryMeter {
            total_pages: frames::total_count() as u64,
            free_pages: frames::free_count() as u64,
        });
        let submission = TaskSubmission {
            sched_class: 2,
            priority: 5,
            cpu_millis: 500,
            // The frames it really holds once placed (ADR-238): what reclaiming it gives back.
            memory_pages: slot.pages(),
            disk_pages: None,
            diff_machine: false,
            task_index: 0,
            job: JobId(2),
            user: UserId(0),
        };
        let now_secs = ActiveHal::ticks_to_ns(ActiveHal::timer_ticks()) / 1_000_000_000;
        let verdict =
            match resident::admit(&mut policy, TaskId(0), Priority(5), now_secs, &submission) {
                Ok(advice) => advice.map(|a| a.verdict),
                Err(_) => {
                    slot.free();
                    return Err("the resident advisor refused it at the memory boundary");
                }
            };
        // SAFETY: single-threaded, IRQs masked; nothing else touches the table meanwhile.
        unsafe {
            (*addr_of_mut!(JOBS)).add(
                name,
                slot,
                kernel_core::jobs::Admission {
                    features: resident::last_features()
                        .unwrap_or(kernel_core::jobs::Admission::NONE.features),
                    submitted_secs: now_secs,
                    verdict,
                },
            )
        }
        .map_err(|slot| {
            slot.free();
            "every background place is taken; `kill` one first"
        })
    })();
    crate::heap::irq_restore(were_enabled);
    started
}

/// Whether any program is left running (ADR-213).
pub fn jobs_live() -> bool {
    // SAFETY: a read of the table on the console's own thread, which is the only one that writes it.
    unsafe { !(*addr_of!(JOBS)).is_empty() }
}

/// One turn for the next background program (ADR-213), from the console's idle loop. A program
/// that ended in it is taken out, its pages given back, and handed to `ended`.
pub fn tick_jobs_live(
    services: &mut dyn kernel_core::progout::ProgramServices,
    ended: &mut dyn FnMut(u32, &kernel_core::jobs::JobName, &kernel_core::shell::ProgramRun),
) {
    // With every program asleep there is no turn to set the machine up for (ADR-287).
    if jobs_asleep() {
        reclaim_jobs(ended);
        return;
    }
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::{JobId, UserId};

    let were_enabled = crate::heap::irq_save();
    let own_gic = gicc_r32(GICC_CTLR) & 1 == 0;
    if own_gic {
        gic_init();
    }
    timer_arm();
    let root_main = vm::active_root();
    // SAFETY: single-threaded, IRQs masked; the table is the console thread's own.
    let jobs = unsafe { &mut *addr_of_mut!(JOBS) };
    let done = jobs.next_turn(now_ns()).and_then(|job| {
        let mut turn = kernel_core::progout::JobTurn {
            services,
            writes: job.writes.as_mut(),
        };
        let outcome = run_slice(&mut job.slot, root_main, &mut turn);
        job.wake_ns = job.slot.nap.wake_ns;
        outcome.map(|outcome| (job.id, outcome))
    });
    // The program's turn ended on the timer this desktop is pumped from, at EL0, where nothing
    // pumps it: pump it here, so a program that never yields cannot freeze the screen.
    #[cfg(feature = "interactive")]
    crate::desktop::tick_pump();
    if own_gic {
        gic_teardown();
    }
    let finished = done.and_then(|(id, outcome)| {
        resident::observe_outcome(JobId(2), UserId(0), outcome);
        jobs.take(id)
    });
    crate::heap::irq_restore(were_enabled);
    if let Some(job) = finished {
        let id = job.id;
        let run = job.slot.finish();
        ended(id, &job.name, &run);
    }
    reclaim_jobs(ended);
}

/// Whether every background program is asleep (ADR-287).
pub fn jobs_asleep() -> bool {
    // SAFETY: a read of the table on the console's own thread, which is the only one that writes it.
    unsafe { (*addr_of!(JOBS)).earliest_wake(now_ns()).is_some() }
}

/// Under memory pressure, take background programs' frames back in the eviction forest's order
/// (ADR-238). Asked after every turn; a machine that is not short answers with one comparison.
fn reclaim_jobs(
    ended: &mut dyn FnMut(u32, &kernel_core::jobs::JobName, &kernel_core::shell::ProgramRun),
) {
    use kernel_core::mlsched::{resident, MemoryMeter};
    use kernel_core::taskfeat::{JobId, Outcome, UserId};

    let meter = MemoryMeter {
        total_pages: frames::total_count() as u64,
        free_pages: frames::free_count() as u64,
    };
    if !meter.under_pressure() {
        return;
    }
    let _ = resident::observe_memory(meter);
    let were_enabled = crate::heap::irq_save();
    // SAFETY: single-threaded, interrupts masked; the table is the console thread's own.
    let gone = kernel_core::reclaim::resident::with(|r| unsafe {
        (*addr_of_mut!(JOBS)).reclaim(r, meter, Slot::pages)
    });
    crate::heap::irq_restore(were_enabled);
    let Some(Ok((_, gone))) = gone else {
        return;
    };
    for job in gone {
        resident::observe_outcome(JobId(2), UserId(0), Outcome::Evicted);
        let mut run = job.slot.finish();
        run.terminated = Some("reclaimed under memory pressure");
        ended(job.id, &job.name, &run);
    }
}

/// What `start` handed job `id` to write with (ADR-300).
pub fn hand_job_writes_live(id: u32, writes: kernel_core::progout::JobWrites) {
    // SAFETY: the console thread's own table; a turn is never in progress while a line runs.
    unsafe { (*addr_of_mut!(JOBS)).hand_writes(id, writes) }
}

/// Every background program, as `jobs` shows it (ADR-213).
pub fn list_jobs(each: &mut dyn FnMut(&kernel_core::jobs::JobFacts)) {
    // SAFETY: a read of the table on the console's own thread, which is the only one that writes it.
    let jobs = unsafe { &*addr_of!(JOBS) };
    for j in jobs.iter() {
        each(&kernel_core::jobs::JobFacts {
            id: j.id,
            name: j.name,
            slices: j.slot.run.slices,
            weight: j.weight,
        });
    }
}

/// `weight ID N` (ADR-239): set a background program's share of turns.
pub fn set_job_weight_live(id: u32, weight: u32) -> Result<u32, Option<u32>> {
    // SAFETY: the console thread's own table; a turn is never in progress while a line runs.
    unsafe { (*addr_of_mut!(JOBS)).set_weight(id, weight) }
}

/// `kill ID` (ADR-213): end a background program now and give back everything it holds.
pub fn kill_job_live(
    id: u32,
) -> Option<(kernel_core::jobs::JobName, kernel_core::shell::ProgramRun)> {
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::{JobId, Outcome, UserId};

    let were_enabled = crate::heap::irq_save();
    // SAFETY: single-threaded, IRQs masked; the table is the console thread's own.
    let job = unsafe { (*addr_of_mut!(JOBS)).take(id) };
    crate::heap::irq_restore(were_enabled);
    let job = job?;
    resident::observe_outcome(JobId(2), UserId(0), Outcome::Evicted);
    Some((job.name, job.slot.finish()))
}

/// Run two **real ring-3 tasks** — own address spaces, own trap frames, real context switches —
/// admitted through the machine's **resident risk advisor** and dispatched by the shared
/// `PriorityScheduler` (REQ-ML-003, ADR-056).
///
/// This is the wiring `kernel-core/src/sched.rs` has documented as the follow-on since it landed,
/// and until it existed the honest statement about the advisor was narrower than it looked: the
/// forest was resident and consulted for every admission on the priority-scheduler path, but this
/// target span its EL0 tasks through `RoundRobin` in [`run_scheduler`], so a *real user-mode task*
/// never reached it. Now one does.
///
/// Nothing about the mechanism changes. The address spaces, the page mappings, the trap frames and
/// the `resume_frame` context switch are the same code [`run_scheduler`] exercises; what differs is
/// that each task is described to the advisor at admission — with the memory it actually mapped, not
/// a made-up number — and that dispatch comes from `PriorityScheduler::schedule_next` instead of the
/// round robin. The advice remains a tiebreak between equals and nothing else, so both tasks run and
/// both exit whatever the forest says.
///
/// Returns `(both_ran_and_exited, every_slice_presented_its_own_magic, both_were_advised)`.
fn run_advised_scheduler() -> (bool, bool, bool) {
    use crate::hal::{ActiveHal, Hal};
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::{JobId, Outcome, TaskSubmission, UserId};

    let root_main = vm::active_root();
    let magics: [u64; NTASK] = [0xC3C3, 0xD4D4];
    let mut roots = [0usize; NTASK];
    let mut code: [Option<frames::PhysFrame>; NTASK] = [None, None];
    let mut stack: [Option<frames::PhysFrame>; NTASK] = [None, None];
    for i in 0..NTASK {
        roots[i] = match vm::build_identity() {
            Some(r) => r,
            None => {
                cleanup_tasks(&roots, &mut code, &mut stack);
                return (false, false, false);
            }
        };
        code[i] = map_user_code(roots[i], USER_CODE_VA, &stub_for(magics[i]));
        stack[i] = map_user_stack(roots[i], USER_STACK_VA);
        if code[i].is_none() || stack[i].is_none() {
            cleanup_tasks(&roots, &mut code, &mut stack);
            return (false, false, false);
        }
    }
    // SAFETY: single-threaded; init the TCBs before any resume.
    unsafe {
        let tcbs = &mut *addr_of_mut!(TCBS);
        for tcb in tcbs.iter_mut() {
            *tcb = Tcb {
                frame: TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, 0, 0),
                done: false,
            };
        }
    }

    let advices_before = resident::stats().map(|s| s.advices).unwrap_or(0);

    // Admission: each task is described to the advisor with what it ACTUALLY holds on this machine —
    // one code page and one stack page — rather than with a plausible-looking constant. A feature
    // vector that does not describe this task is the failure mode `taskfeat.rs` exists to prevent.
    let mut policy = PriorityScheduler::default();
    // The machine's own clock, in seconds — the same quantity `mlstat` later reports, so a boot
    // cannot describe its tasks with one clock and its residency with another.
    let now_secs = ActiveHal::ticks_to_ns(ActiveHal::timer_ticks()) / 1_000_000_000;
    for i in 0..NTASK {
        let submission = TaskSubmission {
            sched_class: 2,
            priority: 5,
            // A cooperative EL0 stub asks for no CPU quota this kernel can measure yet, so it is
            // described with the nominal share a single task of two would take.
            cpu_millis: 500,
            // The pages this task really mapped: its code page and its stack page.
            memory_pages: 2,
            // This kernel has no per-task disk request to report, and says so rather than reporting
            // a zero it did not measure.
            disk_pages: None,
            diff_machine: false,
            task_index: i as u32,
            job: JobId(1),
            user: UserId(0),
        };
        // The allocator's word first (ADR-081): the bounded door judges this REAL task against the
        // frames actually free right now, and a refusal here is a kernel that is out of memory for
        // a two-page task - a failure to be named, never routed around.
        let _ = resident::observe_memory(kernel_core::mlsched::MemoryMeter {
            total_pages: frames::total_count() as u64,
            free_pages: frames::free_count() as u64,
        });
        if let Err(refusal) = resident::admit(
            &mut policy,
            TaskId(i as u64),
            Priority(5),
            now_secs,
            &submission,
        ) {
            kprintln!(
                "[usermode] the memory boundary refused a real task: {:?}",
                refusal
            );
            return (false, false, false);
        }
    }

    let mut order: Vec<(usize, u64)> = Vec::new();
    while let Some(TaskId(id)) = policy.schedule_next() {
        let slot = id as usize;
        sched_report(0, false);
        // SAFETY: roots[slot] identity-maps the kernel; switch into the task's space, resume it until
        // it yields/exits, then restore the scheduler's space. Identical to `run_scheduler`.
        unsafe {
            vm::switch_address_space(roots[slot]);
            resume_frame(&mut (*addr_of_mut!(TCBS))[slot].frame as *mut TrapFrame);
            vm::switch_address_space(root_main);
        }
        // The dispatch is reported to the advisor, so the cell-throughput feature the NEXT advice
        // reads describes this machine rather than a fixture.
        resident::observe_schedule();
        let (mag, exited) = unsafe {
            let s = &*addr_of!(SCHED);
            (s.last_magic, s.exited)
        };
        order.push((slot, mag));
        if exited {
            // SAFETY: single-threaded write of run state.
            unsafe { (*addr_of_mut!(TCBS))[slot].done = true };
            policy.finish(TaskId(id));
            // And so is the outcome: a task that ran to completion is what `Outcome::Finished` means,
            // and it lowers the fail rate a later task is judged against.
            resident::observe_outcome(JobId(1), UserId(0), Outcome::Finished);
        }
        if order.len() > 4 * NTASK {
            break;
        }
    }

    cleanup_tasks(&roots, &mut code, &mut stack);

    // Both tasks must run their four slices and exit. The ORDER is deliberately not asserted: advice
    // may reorder equals, and demanding a fixed interleaving here would be asserting that the advisor
    // had no effect, which is not the invariant. That no task is invented, dropped or starved IS.
    let slices: [usize; NTASK] = [
        order.iter().filter(|(s, _)| *s == 0).count(),
        order.iter().filter(|(s, _)| *s == 1).count(),
    ];
    let both_done = unsafe {
        let t = &*addr_of!(TCBS);
        t[0].done && t[1].done
    };
    let ran_ok = both_done && order.len() == 8 && slices[0] == 4 && slices[1] == 4;
    // Every slice reported the magic of the task that actually ran it: the whole register file
    // survived each context switch, under the advised scheduler exactly as under the round robin.
    let magic_ok = order.iter().all(|(slot, mag)| *mag == magics[*slot]);
    // And the advisor was really consulted about these two REAL tasks.
    let advised = resident::stats()
        .map(|s| s.advices == advices_before + NTASK as u64)
        .unwrap_or(false);
    (ran_ok, magic_ok, advised)
}

/// EL0 spin-task stub for the preemption test: increment x19 (progress) while counting x20 down;
/// if it ever drains x20 it exits (`SYS_EXIT`) — a *bounded* fallback so a NEVER-FIRING timer fails
/// cleanly (the task self-exits, the scheduler sees an unexpected exit) instead of hanging. A
/// working timer preempts long before x20 drains.
/// `loop: add x19,x19,#1 ; subs x20,x20,#1 ; b.ne loop ; mov x8,#EXIT ; svc ; b .`
const STUB_SPIN: [u32; 6] = [
    0x9100_0673, // add  x19, x19, #1   (loop:)
    0xF100_0694, // subs x20, x20, #1
    0x54FF_FFC1, // b.ne loop  (-8)
    0xD280_0068, // movz x8, #3 (SYS_EXIT)
    0xD400_0001, // svc  #0
    0x1400_0000, // b .
];

/// Countdown preloaded into x20: large enough that a working timer preempts before it drains,
/// small enough that a BROKEN timer drains it (task self-exits) well within the VM watchdog.
const SPIN_COUNTDOWN: u64 = 0x2000_0000;

/// Prove **timer-driven (involuntary) preemption**: two EL0 tasks that never yield (tight
/// increment loops, IRQ unmasked) are preempted by the generic-timer IRQ and round-robined by the
/// scheduler. Returns `(both_tasks_preempted_fairly, each_task_progressed_across_preemptions)`.
fn run_preemptive() -> (bool, bool) {
    let root_main = vm::active_root();
    let mut roots = [0usize; NTASK];
    let mut code: [Option<frames::PhysFrame>; NTASK] = [None, None];
    let mut stack: [Option<frames::PhysFrame>; NTASK] = [None, None];
    for i in 0..NTASK {
        roots[i] = match vm::build_identity() {
            Some(r) => r,
            None => {
                cleanup_tasks(&roots, &mut code, &mut stack);
                return (false, false);
            }
        };
        code[i] = map_user_code(roots[i], USER_CODE_VA, &STUB_SPIN);
        stack[i] = map_user_stack(roots[i], USER_STACK_VA);
        if code[i].is_none() || stack[i].is_none() {
            cleanup_tasks(&roots, &mut code, &mut stack);
            return (false, false);
        }
    }
    // Preemptible frames: IRQ unmasked (SPSR 0x340), x20 = bounded fallback countdown.
    // SAFETY: single-threaded; init the TCBs before any resume.
    unsafe {
        let tcbs = &mut *addr_of_mut!(TCBS);
        for tcb in tcbs.iter_mut() {
            let mut f = TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, 0, 0);
            f.spsr = SPSR_EL0T_IRQ;
            f.regs[20] = SPIN_COUNTDOWN;
            *tcb = Tcb {
                frame: f,
                done: false,
            };
        }
    }

    gic_init();
    timer_arm();

    const SLICES: usize = 6;
    let mut counts = [0usize; NTASK];
    let mut last_x19 = [0u64; NTASK];
    let mut seen = [false; NTASK];
    let mut progress_ok = true;
    let mut clean = true; // no task self-exited (i.e. the timer actually fired every slice)
    let mut cur = 0usize;
    for _ in 0..SLICES {
        let slot = cur % NTASK;
        // SAFETY: single-threaded reset of the slice report.
        unsafe {
            let s = &mut *addr_of_mut!(SCHED);
            s.preempted = false;
            s.exited = false;
        }
        // Start the slice budget when the TASK starts, not when the previous preemption was handled
        // (the same reason as the RISC-V twin): the handler re-arms, but the bookkeeping above and
        // two address-space switches then spend that budget in the KERNEL, so on a loaded host a
        // task can resume with CNTP_TVAL already expired and take its interrupt before executing a
        // single increment — which would fail the progress invariant for a reason that has nothing
        // to do with state preservation. CNTP_TVAL_EL0 is a fresh down-counter, so this is exact.
        timer_arm();
        // SAFETY: roots[slot] identity-maps the kernel; run the task until the timer preempts it.
        unsafe {
            vm::switch_address_space(roots[slot]);
            resume_frame(&mut (*addr_of_mut!(TCBS))[slot].frame as *mut TrapFrame);
            vm::switch_address_space(root_main);
        }
        let (was_preempt, was_exit, x19) = unsafe {
            let s = &*addr_of!(SCHED);
            (
                s.preempted,
                s.exited,
                (*addr_of!(TCBS))[slot].frame.regs[19],
            )
        };
        if was_exit || !was_preempt {
            clean = false; // timer never fired (countdown drained) or an unexpected return
            break;
        }
        if seen[slot] && x19 <= last_x19[slot] {
            progress_ok = false; // counter did not advance across the involuntary switch
        }
        seen[slot] = true;
        last_x19[slot] = x19;
        counts[slot] += 1;
        cur = (cur + 1) % NTASK;
    }

    gic_teardown();
    cleanup_tasks(&roots, &mut code, &mut stack);

    let fair = clean && counts.iter().all(|&c| c > 0);
    (fair, progress_ok && clean)
}

/// Prove **real blocking IPC** (gap register Issue 2 / the vehicle for REQ-IPC-009): a receiver that
/// `recv`s an EMPTY endpoint genuinely BLOCKS (is descheduled via `kernel_core::sched`), a sender's
/// `send` WAKES it and the kernel delivers the body across address spaces, and the woken receiver
/// RESUMES — continuing past its `svc` with the body in `x0` and exiting while reporting it. Unlike
/// the non-blocking mailbox (`run_ipc`), this exercises block → wake → deliver → resume with the
/// scheduler in the loop. Two EL0 tasks in separate TTBR0 spaces. Returns
/// `(recv_blocked, send_woke_and_delivered, receiver_resumed_with_body)`.
fn run_blocking_ipc() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let (root_r, root_s) = match vm::build_identity_pair() {
        (Some(r), Some(s)) => (r, s),
        _ => return (false, false, false),
    };
    // Receiver runs the recv→exit stub; sender runs the one-shot syscall stub (send then park).
    let r_code = map_user_code(root_r, USER_CODE_VA, &STUB_RECV_THEN_EXIT);
    let r_stack = map_user_stack(root_r, USER_STACK_VA);
    let s_code = map_user_code(root_s, USER_CODE_VA, &STUB_SYSCALL);
    let s_stack = map_user_stack(root_s, USER_STACK_VA);
    if r_code.is_none() || r_stack.is_none() || s_code.is_none() || s_stack.is_none() {
        for (root, va, f) in [
            (root_r, USER_STACK_VA, r_stack),
            (root_r, USER_CODE_VA, r_code),
            (root_s, USER_STACK_VA, s_stack),
            (root_s, USER_CODE_VA, s_code),
        ] {
            if let Some(f) = f {
                drop_user_page(root, va, f);
            }
        }
        return (false, false, false);
    }

    const BODY: u64 = 0xB10C_CAFE;
    // One shared trial holds the endpoint capability the handler authorizes both send and recv
    // against (cap-gating itself is proved in run_ipc; here we prove BLOCKING). Blocking mode on.
    let mut engine = CapEngine::new(0xB10C, 1000);
    let caps = alloc::vec![engine.mint("ipc", "ipc.msg", Scope::All, Constraints::none())];
    // SAFETY: single-threaded; install the shared trial + endpoint/flag state before any excursion.
    unsafe {
        *addr_of_mut!(ENDPOINT) = None;
        *addr_of_mut!(IPC_RECEIVED) = 0;
        *addr_of_mut!(IPC_RECV_BLOCKED) = false;
        *addr_of_mut!(IPC_BLOCK_MODE) = true;
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine,
            store: Store::new(),
            caps,
            action: "ipc.msg",
            armed: false,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
    }
    let mut recv_tcb = Tcb {
        frame: TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, 0, SYS_RECV),
        done: false,
    };
    let mut send_tcb = Tcb {
        frame: TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, BODY, SYS_SEND),
        done: false,
    };
    let mut sched = RoundRobin::new();
    sched.spawn(TaskId(0)); // receiver
    sched.spawn(TaskId(1)); // sender

    // Step 1 — run the receiver: its recv on the empty endpoint must BLOCK (descheduled).
    // SAFETY: root_r replicates the kernel identity map; switch in, resume, switch back.
    unsafe {
        vm::switch_address_space(root_r);
        resume_frame(&mut recv_tcb.frame as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    let recv_blocked = unsafe { *addr_of!(IPC_RECV_BLOCKED) };
    if recv_blocked {
        sched.block(TaskId(0));
    }

    // Step 2 — run the sender: its send deposits the body; because a receiver is blocked-waiting,
    // the kernel WAKES it (unblock), delivers the body into the receiver's x0, and drains the slot.
    // SAFETY: root_s replicates the kernel identity map; switch in, resume, switch back.
    unsafe {
        vm::switch_address_space(root_s);
        resume_frame(&mut send_tcb.frame as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    let sent = unsafe { (*addr_of!(ENDPOINT)).is_some() };
    let send_woke_and_delivered = if sent && recv_blocked {
        // SAFETY: single-threaded; drain the slot and deliver to the woken receiver.
        let body = unsafe { (*addr_of_mut!(ENDPOINT)).take() }.unwrap_or(0);
        unsafe { *addr_of_mut!(IPC_RECEIVED) = body };
        recv_tcb.frame.regs[0] = body; // deliver the body into the woken receiver's x0
        sched.unblock(TaskId(0));
        body == BODY && sched.state(TaskId(0)) == Some(TaskState::Ready)
    } else {
        false
    };

    // Step 3 — resume the woken receiver: it continues past its recv `svc` with x0 = body, then
    // EXITs reporting x0 as the arg — so a reported magic == BODY proves it received across spaces.
    sched_report(0, false);
    // SAFETY: root_r replicates the kernel identity map; resume the now-Ready receiver.
    unsafe {
        vm::switch_address_space(root_r);
        resume_frame(&mut recv_tcb.frame as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    let (reported, exited) = unsafe {
        let s = &*addr_of!(SCHED);
        (s.last_magic, s.exited)
    };
    let receiver_resumed_with_body = exited && reported == BODY;

    // Restore non-blocking mode + clear the trial; reclaim the leaf pages.
    unsafe {
        *addr_of_mut!(IPC_BLOCK_MODE) = false;
        (*addr_of_mut!(CURRENT)).take();
    }
    drop_user_page(root_r, USER_STACK_VA, r_stack.expect("mapped"));
    drop_user_page(root_r, USER_CODE_VA, r_code.expect("mapped"));
    drop_user_page(root_s, USER_STACK_VA, s_stack.expect("mapped"));
    drop_user_page(root_s, USER_CODE_VA, s_code.expect("mapped"));

    (
        recv_blocked,
        send_woke_and_delivered,
        receiver_resumed_with_body,
    )
}

/// Prove **priority inheritance end-to-end** (REQ-IPC-009 / GAPS2 #5) through the REAL blocking-IPC
/// path — not a hosted re-run. A HIGH-priority EL0 receiver blocks on the endpoint a LOW-priority EL0
/// task must service; with an unrelated MEDIUM task Ready, a priority-BLIND scheduler would run MEDIUM
/// and starve HIGH indirectly (classic priority inversion). Driven by the shared
/// [`PriorityScheduler`], the blocked HIGH waiter DONATES its priority to the LOW holder, so
/// `schedule_next` dispatches the boosted LOW ahead of MEDIUM — LOW services the endpoint, HIGH wakes.
/// MEDIUM is a scheduler-only Ready competitor (the proof is the DISPATCH decision, not its
/// execution). Returns `(inversion_avoided, low_serviced, high_received)`.
fn run_priority_ipc() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let (root_h, root_l) = match vm::build_identity_pair() {
        (Some(h), Some(l)) => (h, l),
        _ => return (false, false, false),
    };
    let h_code = map_user_code(root_h, USER_CODE_VA, &STUB_RECV_THEN_EXIT);
    let h_stack = map_user_stack(root_h, USER_STACK_VA);
    let l_code = map_user_code(root_l, USER_CODE_VA, &STUB_SYSCALL);
    let l_stack = map_user_stack(root_l, USER_STACK_VA);
    if h_code.is_none() || h_stack.is_none() || l_code.is_none() || l_stack.is_none() {
        for (root, va, f) in [
            (root_h, USER_STACK_VA, h_stack),
            (root_h, USER_CODE_VA, h_code),
            (root_l, USER_STACK_VA, l_stack),
            (root_l, USER_CODE_VA, l_code),
        ] {
            if let Some(f) = f {
                drop_user_page(root, va, f);
            }
        }
        return (false, false, false);
    }

    const BODY: u64 = 0x9A9A_5C5C;
    const LOW: TaskId = TaskId(0);
    const MED: TaskId = TaskId(1);
    const HIGH: TaskId = TaskId(2);
    const EP: Endpoint = Endpoint(1);

    // Shared IPC trial (endpoint capability) + blocking mode, exactly as run_blocking_ipc.
    let mut engine = CapEngine::new(0x9A9A, 1000);
    let caps = alloc::vec![engine.mint("ipc", "ipc.msg", Scope::All, Constraints::none())];
    // SAFETY: single-threaded; install the trial + reset endpoint/flag state before any excursion.
    unsafe {
        *addr_of_mut!(ENDPOINT) = None;
        *addr_of_mut!(IPC_RECEIVED) = 0;
        *addr_of_mut!(IPC_RECV_BLOCKED) = false;
        *addr_of_mut!(IPC_BLOCK_MODE) = true;
        *addr_of_mut!(CURRENT) = Some(Trial {
            engine,
            store: Store::new(),
            caps,
            action: "ipc.msg",
            armed: false,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
    }

    // The priority scheduler: LOW services, MED is an unrelated Ready competitor, HIGH receives.
    // A separate capability engine authorizes endpoint acquisition (cap-gated, like real IPC).
    let mut peng = CapEngine::new(0x00EE, 1000);
    let acq = peng.mint("sched", "ep.acquire", Scope::All, Constraints::none());
    let mut ps = PriorityScheduler::new("ep.acquire");
    ps.admit(LOW, Priority(1));
    ps.admit(MED, Priority(5));
    ps.admit(HIGH, Priority(10));
    let _ = ps.acquire(&peng, EP, LOW, &[acq]); // LOW holds the endpoint it will service

    let mut high_tcb = Tcb {
        frame: TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, 0, SYS_RECV),
        done: false,
    };
    let mut low_tcb = Tcb {
        frame: TrapFrame::new_entry(USER_CODE_VA, USER_STACK_TOP, BODY, SYS_SEND),
        done: false,
    };

    // Step 1 — HIGH runs first (highest base) and BLOCKS on the empty endpoint; it then WAITS on the
    // endpoint LOW holds, donating its priority to LOW.
    // SAFETY: root_h replicates the kernel identity map.
    unsafe {
        vm::switch_address_space(root_h);
        resume_frame(&mut high_tcb.frame as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    let high_blocked = unsafe { *addr_of!(IPC_RECV_BLOCKED) };
    if high_blocked {
        let _ = ps.wait(&peng, EP, HIGH, &[acq]);
    }

    // The inheritance decision: LOW is boosted to HIGH's priority, so `schedule_next` dispatches LOW
    // ahead of the Ready MEDIUM — the priority inversion is avoided at the real dispatch point.
    let boosted = ps.effective_priority(LOW) == Priority(10);
    let picked = ps.schedule_next();
    let inversion_avoided = high_blocked && boosted && picked == Some(LOW);

    // Step 2 — run the dispatched LOW: it services the endpoint (sends BODY), which wakes HIGH.
    let low_serviced = if picked == Some(LOW) {
        // SAFETY: root_l replicates the kernel identity map.
        unsafe {
            vm::switch_address_space(root_l);
            resume_frame(&mut low_tcb.frame as *mut TrapFrame);
            vm::switch_address_space(root_main);
        }
        let sent = unsafe { (*addr_of!(ENDPOINT)).is_some() };
        if sent && high_blocked {
            let body = unsafe { (*addr_of_mut!(ENDPOINT)).take() }.unwrap_or(0);
            unsafe { *addr_of_mut!(IPC_RECEIVED) = body };
            high_tcb.frame.regs[0] = body; // deliver into the woken HIGH receiver's x0
            let _ = ps.release(EP, LOW); // hands the endpoint to HIGH (the waiter), unblocking it
            body == BODY
        } else {
            false
        }
    } else {
        false
    };

    // Step 3 — HIGH resumes (now the highest Ready task) and receives the body across spaces.
    sched_report(0, false);
    // SAFETY: root_h replicates the kernel identity map.
    unsafe {
        vm::switch_address_space(root_h);
        resume_frame(&mut high_tcb.frame as *mut TrapFrame);
        vm::switch_address_space(root_main);
    }
    let (reported, exited) = unsafe {
        let s = &*addr_of!(SCHED);
        (s.last_magic, s.exited)
    };
    let high_received = exited && reported == BODY;

    unsafe {
        *addr_of_mut!(IPC_BLOCK_MODE) = false;
        (*addr_of_mut!(CURRENT)).take();
    }
    drop_user_page(root_h, USER_STACK_VA, h_stack.expect("mapped"));
    drop_user_page(root_h, USER_CODE_VA, h_code.expect("mapped"));
    drop_user_page(root_l, USER_STACK_VA, l_stack.expect("mapped"));
    drop_user_page(root_l, USER_CODE_VA, l_code.expect("mapped"));

    (inversion_avoided, low_serviced, high_received)
}

/// Shared VA for the grant-table test — an unused slot in the same `0x5000_xxxx` hole as the other
/// user pages (above QEMU RAM, so it is NOT identity-mapped: a real per-process translation).
const SHARED_VA: usize = 0x5000_5000;

/// Prove the zero-copy shared-memory grant-table (REQ-IPC-008) through the REAL aarch64 MMU path,
/// converting it from hosted-only to VM-gated. The shared `GrantTable` is the arch-independent
/// authority/lifecycle layer (capability check + attenuation + revocation); THIS target's `vm.rs`
/// performs the actual page mapping — the seam the module documents. Proves, live:
///   * a `memory.share` grant maps ONE physical frame into TWO distinct process address spaces
///     (their own TTBR0 roots), so both resolve the SAME physical frame — zero-copy across AS;
///   * establishing the grant is capability-gated (no `memory.share` ⇒ no grant, and we map nothing);
///   * revoking the grant unmaps the grantee's page while leaving the grantor's intact.
///
/// Returns `(cap_gated, shared_across_spaces, revoke_unmaps)`.
fn run_shared_memory() -> (bool, bool, bool) {
    let (root_a, root_b) = match vm::build_identity_pair() {
        (Some(a), Some(b)) => (a, b),
        _ => return (false, false, false),
    };
    let shf = match frames::alloc_zeroed() {
        Some(f) => f,
        None => return (false, false, false),
    };
    let pa = shf.addr();

    // Authority to share is a `memory.share` capability, checked by the SAME CapEngine the pipeline
    // uses. The grant-table records the region owned by proc-a at the frame's physical base.
    let mut engine = CapEngine::new(0x5EED, 1000);
    let share_cap = engine.mint("proc-a", "memory.share", Scope::All, Constraints::none());
    let mut gt = GrantTable::new("memory.share");
    let region = gt.create_region("proc-a", pa as u64, frames::FRAME_SIZE);

    // (cap_gated) Fail-closed: with NO capability offered, the share is refused and nothing maps.
    let denied = gt
        .share(
            &engine,
            region,
            "proc-a",
            "proc-b",
            ShareMode::ReadWrite,
            &[],
        )
        .is_err();
    // …and WITH the capability the share is authorized (attenuation checked in the hosted suite).
    let granted = gt.share(
        &engine,
        region,
        "proc-a",
        "proc-b",
        ShareMode::ReadWrite,
        &[share_cap],
    );
    let cap_gated = denied && granted.is_ok();

    // On the authorized grant, the target maps the ONE frame into BOTH roots at the shared VA.
    let mapped = granted.is_ok()
        && vm::map_page(root_a, SHARED_VA, pa, vm::USER_DATA)
        && vm::map_page(root_b, SHARED_VA, pa, vm::USER_DATA);

    // (shared_across_spaces) Both distinct roots translate the shared VA to the SAME frame — one
    // physical page present in two separate address spaces is exactly zero-copy shared memory.
    let shared_across_spaces = mapped
        && root_a != root_b
        && vm::translate(root_a, SHARED_VA) == Some(pa)
        && vm::translate(root_b, SHARED_VA) == Some(pa);

    // (revoke_unmaps) Revocation PATH: the kernel consults the grant-table's revoke authority and,
    // ONLY on success, tears down the grantee's mapping — so the unmap is a *consequence* of a
    // successful revoke, not an unconditional harness action. The grantor keeps its own access.
    let grant_id = granted.unwrap_or(0);
    let revoke_unmaps = if gt.revoke(grant_id) {
        vm::unmap_page(root_b, SHARED_VA);
        vm::translate(root_b, SHARED_VA).is_none() && vm::translate(root_a, SHARED_VA) == Some(pa)
    } else {
        false
    };

    // Cleanup: unmap the grantor and reclaim the shared frame (the two identity roots are left, as
    // the other multitasking tests do — one-shot boot excursions on a 41k-frame pool).
    vm::unmap_page(root_a, SHARED_VA);
    frames::free(shf);

    (cap_gated, shared_across_spaces, revoke_unmaps)
}

/// `CPACR_EL1.FPEN` = 0b11: floating point and SIMD trap at neither level.
const CPACR_FPEN_OPEN: u64 = 3 << 20;

// Register probes (ADR-330): each is a whole program. `probe EXPECTED` opens one, `done` exits
// with x0.
core::arch::global_asm!(
    r#"
.section .text
.macro probe expected
    .balign 8
    .quad 8802f - 8801f
    .quad \expected
8801:
.endm
.macro done
    mov     x8, #3
    svc     #0
    b       .
8802:
.endm
.balign 8
.global reg_probes_start
reg_probes_start:
// TPIDR_EL0 is the program's own: it survives a yield, and it is gone for the next program.
    probe 0x55
    mov     x0, #0x55
    msr     tpidr_el0, x0
    mov     x0, #0
    mov     x8, #2
    svc     #0
    mrs     x0, tpidr_el0
    done
    probe 0
    mrs     x0, tpidr_el0
    done
    probe 0
    mrs     x0, tpidrro_el0
    done
// Every general register and the flags, written by one and read by the next.
    probe 0x55
    .irp r,1,2,3,4,5,6,7,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    mov     x\r, #0x55
    .endr
    mov     x0, #0xf0000000
    msr     nzcv, x0
    mov     x0, #0x55
    done
    probe 0
    mrs     x0, nzcv
    .irp r,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30
    orr     x0, x0, x\r
    .endr
    done
// An exclusive load left open must not let the next program's exclusive store succeed.
    probe 0
    sub     x2, sp, #16
    ldxr    x1, [x2]
    mov     x0, #0
    done
    probe 1
    sub     x2, sp, #16
    mov     x1, #0
    stxr    w0, x1, [x2]
    done
// Counters, timers, the debug channel, TPIDR2 and the interrupt mask are refused.
    probe -1
    mrs     x0, pmccntr_el0
    done
    probe -1
    mrs     x0, pmcr_el0
    done
    probe -1
    mrs     x0, cntvct_el0
    done
    probe -1
    mrs     x0, cntpct_el0
    done
    probe -1
    mrs     x0, cntp_ctl_el0
    done
    probe -1
    mrs     x0, cntv_ctl_el0
    done
    probe -1
    mrs     x0, S3_3_C13_C0_5        // TPIDR2_EL0
    done
    probe -1
    mrs     x0, S2_3_C0_C4_0         // DBGDTR_EL0
    done
    probe -1
    msr     daifset, #2
    done
.global reg_probes_end
reg_probes_end:
.purgem probe
.purgem done
"#
);

/// The probe records assembled above.
fn probe_table() -> &'static [u8] {
    extern "C" {
        static reg_probes_start: u8;
        static reg_probes_end: u8;
    }
    // SAFETY: the two symbols bound one run of bytes in the kernel image, readable and unchanging.
    unsafe {
        let start = core::ptr::addr_of!(reg_probes_start);
        let end = core::ptr::addr_of!(reg_probes_end);
        core::slice::from_raw_parts(start, end as usize - start as usize)
    }
}

/// `PMUSERENR_EL0`: EN, SW, CR and ER, everything EL0 can be given.
const PMUSERENR_OPEN: u64 = 0xf;
/// `CNTKCTL_EL1`: EL0 access to both counters and both timers.
const CNTKCTL_OPEN: u64 = (1 << 9) | (1 << 8) | (1 << 1) | 1;

/// Leave the canary in `d0` and EL0/EL1 floating point enabled: what a program must not see
/// (ADR-325). `resume_frame` has to close it again.
fn plant_canaries() {
    // SAFETY: a softfloat kernel keeps nothing in these registers. `.inst` is `fmov d0, x9`.
    unsafe {
        core::arch::asm!("msr cpacr_el1, {on}", "isb", ".inst 0x9e670120",
            "msr tpidr_el0, x9", "msr tpidrro_el0, x9", "msr pmuserenr_el0, {pmu}",
            "msr cntkctl_el1, {cnt}", "msr mdscr_el1, xzr",
            on = in(reg) CPACR_FPEN_OPEN, pmu = in(reg) PMUSERENR_OPEN, cnt = in(reg) CNTKCTL_OPEN, in("x9") kernel_core::elf::FP_KERNEL_CANARY,
            options(nomem, nostack))
    };
}

/// Prove the EL0 boundary + multitasking + process-info invariants live. `Ok(n)` all passed;
/// `Err((idx,name))` identifies first failure.
pub fn selftest() -> Result<u32, (u32, &'static str)> {
    install_vectors();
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

    // 1 — an EL0 process with NO capability cannot cross the boundary: syscall denied, no effect.
    let (allowed, events) = run_syscall(false);
    check!(
        !allowed && events == 0,
        "el0: uncapable process — syscall denied at the boundary, zero effect"
    );

    // 2 — a capability-granted EL0 process performs EXACTLY the authorized effect (one event).
    let (allowed, events) = run_syscall(true);
    check!(
        allowed && events == 1,
        "el0: capable process — syscall authorized via the same CapEngine, one event recorded"
    );

    // 3 — hardware isolation: an EL0 read of kernel memory faults and is contained (not fatal).
    let (held, fault_va) = run_isolation();
    check!(
        held && fault_va == addr_of!(KERNEL_CTX) as usize,
        "el0: EL0 read of kernel memory faults — address-space isolation holds"
    );

    // 4 & 5 — per-process address spaces: a page private to process A is reachable by A but NOT
    // by process B at the SAME virtual address (each process has its own TTBR0 space).
    let (a_reached, b_isolated, b_fault_va) = run_cross_process_isolation();
    check!(
        a_reached,
        "el0: process A reaches a page in its own address space (mapped VA resolves)"
    );
    check!(
        b_isolated && b_fault_va == VA_P,
        "el0: process B cannot reach A's page at the same VA — per-process isolation holds"
    );

    // 6, 7 & 8 — cooperative multitasking with per-task address spaces: two EL0 tasks in SEPARATE
    // TTBR0 spaces context-switch via yield under a round-robin scheduler, each resuming with full
    // register state, and the two tasks occupy genuinely distinct address spaces.
    let (order_ok, magic_ok, spaces_distinct) = run_scheduler();
    check!(
        order_ok,
        "el0: round-robin scheduler runs two tasks (each in its own space) A,B,A,B,... to completion"
    );
    check!(
        magic_ok,
        "el0: each task resumes with its own magic at the shared VA — full context + per-slice AS switch"
    );
    check!(
        spaces_distinct,
        "el0: the two scheduled tasks occupy distinct TTBR0 address spaces"
    );

    // The resident risk advisor is consulted about REAL ring-3 tasks, not only about the
    // commissioning workload (REQ-ML-003, ADR-056). Same address spaces, same trap frames, same
    // `resume_frame` context switch as the round-robin run above; what differs is that each task is
    // described to the advisor at admission with the memory it actually mapped, dispatch comes from
    // `PriorityScheduler`, and the dispatch and the exit are fed back into what the NEXT advice
    // reads. The interleaving is deliberately NOT asserted — advice may reorder equals, and
    // demanding a fixed order would be asserting the advisor had no effect. That both tasks get
    // every slice and both exit IS asserted: no task invented, dropped or starved.
    let (advised_ran, advised_magic, both_advised) = run_advised_scheduler();
    check!(
        advised_ran,
        "el0: two REAL ring-3 tasks admitted through the resident advisor each get every slice and exit"
    );
    check!(
        advised_magic,
        "el0: the full register file survives each context switch under the advised scheduler too"
    );
    check!(
        both_advised,
        "el0: the advisor was consulted once per real user-mode task — a live spawn reaches the model"
    );

    // 9 & 10 — timer-driven (involuntary) preemption: two non-yielding EL0 tasks are preempted by
    // the generic-timer IRQ and round-robined; each resumes with its progress counter intact.
    let (preempt_fair, preempt_progress) = run_preemptive();
    check!(
        preempt_fair,
        "el0: generic-timer IRQ preempts two non-yielding tasks — scheduler round-robins both"
    );
    check!(
        preempt_progress,
        "el0: each task's register counter advances across timer preemptions — state preserved"
    );

    // 11, 12 & 13 — capability-secure kernel IPC (gap register Issue 2): a message crosses from one
    // EL0 process to another in a DIFFERENT address space only through the kernel endpoint, gated by
    // the same CapEngine; an uncapable sender/receiver is denied fail-closed.
    let (delivered, send_denied, recv_denied) = run_ipc();
    check!(
        delivered,
        "el0: capability-secure IPC — message delivered kernel-mediated across distinct address spaces"
    );
    check!(
        send_denied,
        "el0: IPC send without the ipc.send capability is denied — endpoint untouched (fail-closed)"
    );
    check!(
        recv_denied,
        "el0: IPC recv without the ipc.recv capability is denied — queued message intact (fail-closed)"
    );

    // 14, 15 & 16 — zero-copy shared memory (gap register Issue 2 / REQ-IPC-008): a memory.share
    // grant maps ONE physical frame into TWO distinct process address spaces (zero-copy across AS),
    // establishing it is capability-gated (fail-closed), and revocation unmaps the grantee's page.
    let (cap_gated, shared_across_spaces, revoke_unmaps) = run_shared_memory();
    check!(
        cap_gated,
        "el0: shared-memory grant is capability-gated — no memory.share ⇒ no grant, nothing mapped (fail-closed)"
    );
    check!(
        shared_across_spaces,
        "el0: grant-table maps one frame into two distinct TTBR0 spaces — zero-copy shared memory across address spaces"
    );
    check!(
        revoke_unmaps,
        "el0: a successful grant revoke gates the unmap of the grantee's page; the grantor keeps access"
    );

    // 17, 18 & 19 — real BLOCKING IPC (gap register Issue 2; the vehicle for REQ-IPC-009): a receiver
    // that recv's an empty endpoint BLOCKS (descheduled via kernel_core::sched), a sender's send WAKES
    // it and delivers the body across address spaces, and the woken receiver RESUMES past its svc with
    // the body in x0 and exits reporting it.
    let (recv_blocked, send_woke, receiver_resumed) = run_blocking_ipc();
    check!(
        recv_blocked,
        "el0: recv on an empty endpoint BLOCKS the receiver — it is descheduled (kernel_core::sched)"
    );
    check!(
        send_woke,
        "el0: a send WAKES the blocked receiver (unblock ⇒ Ready) and delivers the body across spaces"
    );
    check!(
        receiver_resumed,
        "el0: the woken receiver RESUMES past its svc with the body in x0 and exits reporting it"
    );

    // 20, 21 & 22 — priority inheritance end-to-end (REQ-IPC-009 / GAPS2 #5) over the real blocking-IPC
    // path: a HIGH receiver blocks on the endpoint a LOW task services; the blocked HIGH donates its
    // priority so the boosted LOW is dispatched ahead of a Ready MEDIUM (inversion avoided), LOW
    // services, and HIGH wakes with the body.
    let (inversion_avoided, low_serviced, high_received) = run_priority_ipc();
    check!(
        inversion_avoided,
        "el0: blocked HIGH donates to the LOW endpoint holder — scheduler dispatches boosted LOW over Ready MEDIUM"
    );
    check!(
        low_serviced,
        "el0: the boosted LOW runs and services the endpoint (sends), waking HIGH"
    );
    check!(
        high_received,
        "el0: HIGH resumes as highest-priority and receives the body across address spaces"
    );

    // The task supervisor's policy and end-to-end kill/reclaim/continue path are live in THIS kernel
    // (REQ-REL-002, ADR-042). An undeclared EL0 fault must kill one task, reclaim its space, and leave
    // the machine able to admit another task.
    {
        use kernel_core::faultclass::{classify, from_x86_error_code, verdict};
        use kernel_core::sched::TaskId;
        use kernel_core::supervisor::{Supervisor, SupervisorAction, TerminationReason};
        let mut probe = Supervisor::new();
        let user = from_x86_error_code(0b100); // user, not present
        let ukind = classify(&user);
        let contained = probe.on_fault(Some(TaskId(1)), ukind, verdict(ukind));
        let kernelf = from_x86_error_code(0b011); // kernel write to a present page
        let kkind = classify(&kernelf);
        let escalated = probe.on_fault(Some(TaskId(2)), kkind, verdict(kkind));
        check!(
            contained == SupervisorAction::TaskTerminated(TerminationReason::Fault(ukind))
                && !probe.may_run(TaskId(1))
                && matches!(escalated, SupervisorAction::Escalate(_))
                && probe.may_run(TaskId(2))
                && probe.escalations() == 1,
            "supervisor: the policy is live in this kernel — a user fault terminates that task, a kernel fault escalates"
        );
        check!(
            supervisor().terminated() == 0 && supervisor().escalations() == 0,
            "supervisor: no task was terminated during this boot (every fault here was a declared trial)"
        );
    }

    {
        let before = supervisor().terminated();
        let dead = run_unexpected_fault();
        check!(
            dead != 0 && supervisor().terminated() == before + 1,
            "supervisor: undeclared EL0 fault terminates exactly one task and boot continues"
        );
        check!(
            !supervisor().may_run(kernel_core::sched::TaskId(dead))
                && matches!(
                    supervisor().reason(kernel_core::sched::TaskId(dead)),
                    Some(kernel_core::supervisor::TerminationReason::Fault(_))
                ),
            "supervisor: terminated EL0 task is never runnable and records fault reason"
        );
        let (held, _va) = run_isolation();
        check!(
            held,
            "supervisor: later EL0 task runs after faulted address-space teardown"
        );
    }

    let (_denied_info, denied_allowed) = run_process_info(false);
    check!(
        !denied_allowed,
        "process-info: no process.inspect capability is denied at the EL0 boundary"
    );
    let (granted_info, granted_allowed) = run_process_info(true);
    let (terminated, escalations) = kernel_core::syscall::unpack_process_info(granted_info);
    check!(
        granted_allowed
            && (terminated as usize, escalations as usize)
                == (supervisor().terminated(), supervisor().escalations()),
        "process-info: capability-bound EL0 query returns live supervisor counters"
    );

    // IPC across address spaces, timed (ADR-179): the number is REPORTED, never gated.
    let (crossed, ns_per_rt, grown) = run_ipc_pingpong(IPC_BENCH_ROUND_TRIPS);
    kprintln!(
        "[bench] ipc: {} cross-address-space round trips | {} ns/round-trip (4 EL0 entries, 4 syscall traps, 8 TTBR0 switches each) | heap +{} B",
        IPC_BENCH_ROUND_TRIPS,
        ns_per_rt,
        grown
    );
    check!(
        crossed && grown == 0,
        "ipc: a thousand round trips between two address spaces all cross intact, and the heap does not move"
    );
    // Programs from the namespace's format, contained (ADR-201, ADR-202): `hello` exits with its
    // status; `trap` executes an undefined instruction and costs exactly that task; sixteen more
    // faulting runs hold no death record and give back every frame and live heap byte.
    {
        use kernel_core::elf::{
            build, hello_code, judge, probe_held, register_probes, spin_code, trap_code,
            HELLO_STATUS,
        };
        let t = PROGRAM_TARGET;
        let hello = build(t, hello_code(t.machine));
        let trap = build(t, trap_code(t.machine));
        let ran = judge(&hello, t).ok().and_then(|p| {
            run_program(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        check!(
            ran.as_ref().is_some_and(|r| r.exited && r.status == HELLO_STATUS && r.terminated.is_none()),
            "run: a program image from the namespace format runs in user mode and exits with its status (55)"
        );
        // Programs speak (ADR-204): `hello`'s line reaches the console; a write outside the
        // program's two pages, straddling their end, or past the copy budget is refused with nothing
        // kept; a flood keeps exactly the sink's bound and counts the rest.
        check!(
            ran.as_ref()
                .is_some_and(|r| r.output == kernel_core::elf::HELLO_LINE && r.dropped == 0),
            "write: a program's line reaches the console through SYS_WRITE_CONSOLE"
        );
        // A program written in Rust (ADR-205): the seeded `hello`, compiled from userland/ for this
        // CPU, is judged and runs exactly as the hand-assembled one does.
        let rust = judge(USERLAND_HELLO, t).ok().and_then(|p| {
            run_program(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        check!(
            rust.is_some_and(|r| r.exited
                && r.status == HELLO_STATUS
                && r.output == kernel_core::elf::HELLO_LINE),
            "run: hello built from Rust source in userland/ runs, prints its line and exits with 55"
        );
        // Arguments (ADR-206): handed at entry, greeted back; one byte past the bound is refused
        // before anything runs.
        let greeted = judge(USERLAND_HELLO, t).ok().and_then(|p| {
            run_program(
                &p,
                b"World",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        check!(
            greeted.is_some_and(|r| r.exited && r.output == b"hello from user mode: World\n"),
            "run: a program is handed its arguments at entry and reads them from its own stack page"
        );
        let too_many = [b'a'; kernel_core::elf::MAX_ARGS + 1];
        check!(
            judge(USERLAND_HELLO, t)
                .ok()
                .and_then(|p| run_program(
                    &p,
                    &too_many,
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES
                ))
                .is_none(),
            "run: arguments past the bound are refused before the program starts"
        );
        // Programs read the namespace that started them (ADR-207), over a scratch namespace the
        // suite formats itself: served through the program's frames, refused by name otherwise,
        // and allocating nothing per read.
        {
            use kernel_core::fs::Filesystem;
            use kernel_core::progout::{FsServices, NoServices, ProgramServices};
            let mut dev =
                kernel_core::storage::MemBlockDevice::new(kernel_core::fs::FILE_DATA_START + 16);
            let mounted = Filesystem::format(&mut dev)
                .ok()
                .and_then(|_| Filesystem::mount(&mut dev).ok());
            let Some(mut fs) = mounted else {
                return Err((n + 1, "read: the suite's scratch namespace would not mount"));
            };
            let created = fs.create(&mut dev, "note", b"just words").is_ok();
            let run = |img: &[u8], a: &[u8], svc: &mut dyn ProgramServices| {
                judge(img, t).ok().and_then(|p| {
                    let p = &p;
                    run_program(p, a, svc, PROGRAM_SLICES)
                })
            };
            let mut svc = FsServices { fs: &fs, dev: &dev };
            let read = run(USERLAND_PROBE, b"read", &mut svc);
            check!(
                created
                    && read
                        .is_some_and(|r| r.exited && r.status == 10 && r.output == b"just words"),
                "read: a program reads an object from the namespace that started it"
            );
            let shown = run(USERLAND_SHOW, b"note", &mut svc);
            let bare = run(USERLAND_PROBE, b"read", &mut NoServices);
            check!(
                shown.is_some_and(|r| r.status == 10 && r.output == b"just words\n")
                    && bare
                        .is_some_and(|r| r.exited && r.status == u64::MAX && r.output.is_empty()),
                "read: `show` prints an object; a run handed no namespace is refused"
            );
            // A program with real mutable globals (ADR-210): its `.data` arrives as the image
            // declared it (40), its `.bss` arrives zeroed, both are writable, and a read of the
            // namespace lands in a global buffer on the writable page.
            let counted = run(USERLAND_COUNTER, b"", &mut svc);
            check!(
                counted.is_some_and(|r| r.exited && r.status == 55 && r.output.is_empty()),
                "data: a program's .data arrives as declared and its .bss arrives zeroed, both writable"
            );
            let into_globals = run(USERLAND_COUNTER, b"note", &mut svc);
            check!(
                into_globals.is_some_and(|r| r.exited
                    && r.status == 65
                    && r.output == b"counter read: just words\n"),
                "data: an object read by a program lands in a buffer on its writable page"
            );
            // A program whose code is three pages (ADR-211): every page the segment declares is
            // mapped, so the table it sums is all there and its exit value is the whole sum.
            let big = run(USERLAND_BIG, b"", &mut svc);
            check!(
                big.is_some_and(|r| r.exited
                    && r.status == 0x5839_3C00
                    && r.output == b"big ran\n"),
                "code: a program larger than one page runs, with every page of its segment mapped"
            );
            // A program whose writable memory is three pages (ADR-214): each page arrives zeroed
            // and distinct (a fill of 1, 2, 3 sums to 24,576), and a read lands in the second.
            let wide = run(USERLAND_WIDE, b"", &mut svc);
            let wide_read = run(USERLAND_WIDE, b"note", &mut svc);
            check!(
                wide.is_some_and(|r| r.exited && r.status == 24_576 && r.output.is_empty())
                    && wide_read.is_some_and(|r| r.exited
                        && r.status == 25_601
                        && r.output == b"wide read: just words\n"),
                "data: a program with three pages of writable memory gets each one zeroed and distinct, and reads into its second"
            );
            // Writable memory grown at run time (ADR-230): a top past the ceiling is refused, eight
            // pages arrive zeroed and distinct (a fill of 10..17 sums to 442,368), a read lands in
            // the last, and asking for less never shrinks.
            let grown = run(USERLAND_WIDE, b"grow", &mut svc);
            check!(
                grown.is_some_and(|r| r.exited
                    && r.status == 442_368
                    && r.output == b"wide grow: just words\n"),
                "brk: a program grows its writable memory by whole zeroed pages, inside its ceiling, and reads into them"
            );
            // A program that draws (ADR-215): a gate image has no live desktop, so its frame is
            // admitted from its data pages, refused, and it ends cleanly having shown none.
            let drawn = run(USERLAND_DRAW, b"once", &mut svc);
            check!(
                drawn.is_some_and(|r| r.exited && r.status == 0 && r.terminated.is_none()),
                "present: a frame with no live desktop to show it is refused and the program ends cleanly"
            );
            // The clock (ADR-222): two readings a program takes move forward.
            let clocked = run(USERLAND_SNAKE, b"clock", &mut svc);
            check!(
                clocked.is_some_and(|r| r.exited && r.status == 1),
                "clock: a program's two readings of the machine's clock move forward"
            );
            // Input (ADR-216): a program that holds no window is refused when it asks for input.
            let polled = run(USERLAND_DRAW, b"poll", &mut svc);
            check!(
                polled.is_some_and(|r| r.exited && r.status == 7),
                "input: a program with no window of its own is refused the window's input"
            );
            // A game (ADR-222): with no live desktop its first frame is refused, and it ends
            // cleanly with a score of nothing (2000 + 0).
            let played = run(USERLAND_SNAKE, b"", &mut svc);
            check!(
                played.is_some_and(|r| r.exited && r.status == 2000 && r.terminated.is_none()),
                "game: snake with no desktop to play on ends cleanly with no score"
            );
            let refused = [
                &b"codebuf"[..],
                b"straddle",
                b"outside",
                b"noname",
                b"pastend",
            ]
            .iter()
            .all(|case| {
                run(USERLAND_PROBE, case, &mut svc)
                    .is_some_and(|r| r.exited && r.status == u64::MAX)
            });
            check!(
                refused,
                "read: a buffer in the code page, a name straddling the pages or outside them, an empty name, and a buffer past the stack are refused"
            );
            if STORMS {
                let gross = |case: &[u8], svc: &mut dyn ProgramServices| {
                    let before = crate::heap::used_bytes();
                    let r = run(USERLAND_PROBE, case, svc);
                    (
                        crate::heap::used_bytes() - before,
                        r.is_some_and(|r| r.exited && r.status == 10),
                    )
                };
                let (few, few_ok) = gross(b"loop16", &mut svc);
                let (many, many_ok) = gross(b"loop256", &mut svc);
                crate::kprintln!(
                    "[usermode] read storm: 16 reads moved the gross heap {} B, 256 reads {} B",
                    few,
                    many
                );
                check!(
                    few_ok && many_ok && few == many,
                    "read: 256 reads allocate exactly what 16 do - nothing per read"
                );
            }
            // Programs write what their operator named (ADR-286): the object is replaced whole, and
            // everything else a program may point the call at is refused with nothing changed.
            use kernel_core::shell::RunServices;
            let admin = kernel_core::login::Role::Admin;
            let mut write = |img: &[u8], case: &[u8], named: &str| {
                let mut svc = RunServices::new(&mut fs, &mut dev, admin, None, named);
                let r = run(img, case, &mut svc);
                let wrote = svc.wrote;
                (
                    r.map(|r| (r.exited, r.status)),
                    wrote,
                    fs.read(&dev, "note"),
                )
            };
            let replaced = write(USERLAND_PROBE, b"write", "note");
            let refused = [
                (&b"write"[..], ""),
                (b"unnamed", "note"),
                (b"codesrc", "note"),
                (b"srcpast", "note"),
                (b"toolong", "note"),
                (b"private .users", ".users"),
            ]
            .iter()
            .all(|(case, named)| {
                let (r, wrote, note) = write(USERLAND_PROBE, case, named);
                r == Some((true, u64::MAX)) && wrote == 0 && note.is_ok_and(|b| b == b"new words")
            });
            check!(
                replaced.0 == Some((true, 9))
                    && replaced.1 == 1
                    && replaced.2.is_ok_and(|b| b == b"new words"),
                "write: a program replaces an object its operator named"
            );
            check!(
                refused,
                "write: an object nobody named, the account record, bytes in the code page or past the stack, and too many are refused with nothing changed"
            );
            let listed = fs
                .replace(&mut dev, "note", b"pear\nfig\n\napple\n")
                .is_ok();
            let mut svc = RunServices::new(&mut fs, &mut dev, admin, None, "note");
            let sorted = run(USERLAND_SORT, b"note", &mut svc);
            check!(
                listed
                    && sorted.is_some_and(|r| r.exited && r.status == 4 && r.output.is_empty())
                    && fs
                        .read(&dev, "note")
                        .is_ok_and(|b| b == b"\napple\nfig\npear\n"),
                "write: `sort` puts an object's lines in order and writes it back"
            );
            // A background job writes what `start` named (ADR-300): of two `probe write` jobs, the one
            // handed `note` replaces it and the one handed another name does not; and with the
            // console locked even the first is refused.
            {
                use kernel_core::progout::JobWrites;
                use kernel_core::shell::JobServices;
                let mut jobs = |named: &[&str], locked: bool| {
                    let reset = fs.replace(&mut dev, "note", b"just words").is_ok();
                    let mut ids = [0u32; 2];
                    for (id, name) in ids.iter_mut().zip(named) {
                        let p = judge(USERLAND_PROBE, t).ok()?;
                        *id = start_program_live("writer", &p, b"write").ok()?;
                        hand_job_writes_live(*id, JobWrites::new(name, None, admin)?);
                    }
                    let mut ended: [(u32, u64); 2] = [(0, 0); 2];
                    let mut over = 0;
                    let mut svc = JobServices {
                        fs: &mut fs,
                        dev: &mut dev,
                        user: None,
                        role: admin,
                        locked,
                        wrote: None,
                    };
                    let mut turns = 0;
                    while jobs_live() && turns < 64 {
                        tick_jobs_live(&mut svc, &mut |id, _, run| {
                            if let Some(e) = ended.get_mut(over) {
                                *e = (id, run.status);
                            }
                            over += 1;
                        });
                        turns += 1;
                    }
                    let note = svc.fs.read(svc.dev, "note").ok()?;
                    let status = |i: usize| ended.iter().find(|e| e.0 == ids[i]).map(|e| e.1);
                    (reset && !jobs_live()).then(|| (status(0), status(1), note))
                };
                check!(
                    jobs(&["note", "other"], false).is_some_and(|(a, b, note)| a == Some(9)
                        && b == Some(u64::MAX)
                        && note == b"new words"),
                    "write: a background job writes the object `start` named, and one handed another name writes nothing"
                );
                check!(
                    jobs(&["note"], true)
                        .is_some_and(|(a, _, note)| a == Some(u64::MAX) && note == b"just words"),
                    "write: a background job writes nothing while the console is locked"
                );
            }
            let _ = fs.replace(&mut dev, "note", b"\napple\nfig\npear\n");
            // Programs walk the namespace (ADR-292): every name but the machine's own records,
            // and each pointer a walk takes is checked as a read's is.
            let records = [kernel_core::login::RECORD, kernel_core::login::OWNERS]
                .iter()
                .all(|r| fs.create(&mut dev, r, b"secret").is_ok());
            let extra = fs.create(&mut dev, "b", b"123").is_ok();
            let mut svc = FsServices { fs: &fs, dev: &dev };
            let tallied = run(USERLAND_TALLY, b"", &mut svc);
            check!(
                records
                    && extra
                    && tallied.is_some_and(|r| r.exited
                        && r.status == 2
                        && r.output == b"tally: 2 object(s), 19 byte(s)\n"),
                "list: a program walks every object but the account and ownership records"
            );
            let refused = [
                &b"listcode"[..],
                b"listshort",
                b"listpast",
                b"listoutside",
                b"listlong",
            ]
            .iter()
            .all(|case| {
                run(USERLAND_PROBE, case, &mut svc)
                    .is_some_and(|r| r.exited && r.status == u64::MAX)
            });
            let bare = run(USERLAND_TALLY, b"", &mut NoServices);
            check!(
                refused
                    && bare.is_some_and(|r| r.status == u64::MAX
                        && r.output == b"tally: refused\n"),
                "list: a buffer in code, too small or past the stack, a name outside or too long, and no namespace are refused"
            );
        }
        let cv = t.code_va;
        let write = |addr: u64, len: u64| {
            let img = build(t, &kernel_core::elf::writer_code(t.machine, addr, len));
            judge(&img, t).ok().and_then(|p| {
                run_program(
                    &p,
                    b"",
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            })
        };
        // Below the code pages, straddling the last page's end, and past the copy budget: a
        // program's window is its code pages, its stack and (if it has one) its data page.
        let refused = [
            (cv - 0x1000, 8),
            (PROGRAM_STACK_TOP as u64 - 4, 8),
            (cv, 65_537),
        ]
        .iter()
        .all(|&(a, l)| {
            write(a, l).is_some_and(|r| r.exited && r.status == u64::MAX && r.output.is_empty())
        });
        check!(
            refused,
            "write: a range outside the program's pages, straddling their end, or past the copy budget is refused and nothing is kept"
        );
        let flood = write(cv, 200);
        check!(
            flood.is_some_and(|r| r.exited
                && r.status == 56
                && r.output.len() == kernel_core::progout::CAPACITY
                && r.dropped == 144),
            "write: a flood keeps exactly the console's 256-byte bound and counts the other 144 bytes"
        );
        // The write path allocates nothing per call (ADR-086 storm discipline): the gross heap
        // watermark moves exactly as much across 1024 writes as across 16.
        if STORMS {
            let gross = |count: u64| {
                let img = build(t, &kernel_core::elf::loop_writer_code(t.machine, count, 16));
                let before = crate::heap::used_bytes();
                let r = judge(&img, t).ok().and_then(|p| {
                    run_program(
                        &p,
                        b"",
                        &mut kernel_core::progout::NoServices,
                        PROGRAM_SLICES,
                    )
                });
                (crate::heap::used_bytes() - before, r)
            };
            // One run first, unmeasured: anything allocated once per boot on a run's path (the
            // advisor's tables, a lazily grown map) lands there and not in either side.
            let _ = gross(16);
            let (few, few_run) = gross(16);
            let (many, many_run) = gross(1024);
            crate::kprintln!(
            "[usermode] write storm: 16 writes moved the gross heap {} B, 1024 writes {} B ({:?} / {:?} slices)",
            few,
            many,
            few_run.as_ref().map(|r| (r.slices, r.dropped)),
            many_run.as_ref().map(|r| (r.slices, r.dropped))
        );
            check!(
                few == many
                    && few_run.is_some_and(|r| r.exited && r.output.len() == 256 && r.dropped == 0)
                    && many_run.is_some_and(|r| r.exited
                        && r.output.len() == 256
                        && r.dropped == 1008 * 16),
                "write: 1024 writes allocate exactly what 16 do - nothing per call"
            );
        }
        let before = supervisor().terminated();
        let trapped = judge(&trap, t).ok().and_then(|p| {
            run_program(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        check!(
            trapped.is_some_and(|r| r.terminated.is_some() && !r.exited)
                && supervisor().terminated() == before + 1,
            "run: a program whose first instruction is undefined is TERMINATED by the supervisor and the machine continues"
        );
        // A program that never yields (ADR-203): the timer ends every slice, the budget ends it.
        let spin = build(t, spin_code(t.machine));
        let spun = judge(&spin, t).ok().and_then(|p| {
            run_program(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                BOOT_SPIN_SLICES,
            )
        });
        check!(
            spun.is_some_and(|r| !r.exited && r.terminated.is_none() && r.preempted == BOOT_SPIN_SLICES),
            "run: a program that never yields is preempted by the timer every slice and abandoned at its budget"
        );
        let after_spin = judge(&hello, t).ok().and_then(|p| {
            run_program(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        check!(
            after_spin.is_some_and(|r| r.exited && r.status == HELLO_STATUS),
            "run: after an abandoned spinner, a program still runs and exits with its status"
        );
        // Programs run together (ADR-212): the spinner is admitted first and never yields, yet
        // `hello` finishes while it is still running, the faulting one is charged alone, and the
        // set gives back every frame and heap byte it took. The operator's budget, not the boot
        // spinner's: on a starved host four slices end the spinner before the others are done.
        let (frames0, heap0) = (frames::free_count(), crate::heap::live_bytes());
        let together = match (judge(&spin, t), judge(&hello, t), judge(&trap, t)) {
            (Ok(s), Ok(h), Ok(f)) => run_programs(
                &[(&s, b""), (&h, b""), (&f, b"")],
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            ),
            _ => None,
        };
        check!(
            together.as_deref().is_some_and(|r| r.len() == 3
                && !r[0].exited
                && r[0].terminated.is_none()
                && r[0].preempted == PROGRAM_SLICES
                && r[1].exited
                && r[1].status == HELLO_STATUS
                && r[2].terminated.is_some()
                && r[1].ended_at < r[0].ended_at
                && r[2].ended_at < r[0].ended_at),
            "together: a program and a faulting one finish while a spinner admitted before them still runs; each is charged its own end"
        );
        drop(together);
        check!(
            frames::free_count() == frames0 && crate::heap::live_bytes() == heap0,
            "together: three programs run at once give back every frame and heap byte"
        );
        // Programs left running (ADR-213): a spinner and `hello` started in the background; turns
        // are given until `hello` ends on its own, a foreground `run` works while the spinner is
        // still live, `kill` ends the spinner, and every frame and heap byte comes back.
        let (frames0, heap0) = (frames::free_count(), crate::heap::live_bytes());
        let (spin_job, hello_job) = match (judge(&spin, t), judge(&hello, t)) {
            (Ok(s), Ok(h)) => (
                start_program_live("spin", &s, b""),
                start_program_live("hello", &h, b""),
            ),
            _ => (Err("judge"), Err("judge")),
        };
        let mut ended: Option<(u32, kernel_core::shell::ProgramRun)> = None;
        let mut turns = 0;
        while ended.is_none() && turns < 64 {
            tick_jobs_live(&mut kernel_core::progout::NoServices, &mut |id, _, run| {
                ended = Some((id, run.clone()))
            });
            turns += 1;
        }
        let foreground = judge(&hello, t).ok().and_then(|p| {
            run_program(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        let mut listed = 0;
        list_jobs(&mut |j| {
            if j.name.as_str() == "spin" && j.slices > 0 {
                listed += 1;
            }
        });
        let killed = spin_job.ok().and_then(kill_job_live);
        check!(
            hello_job.is_ok()
                && ended.as_ref().is_some_and(|(id, r)| Ok(*id) == hello_job
                    && r.exited
                    && r.status == HELLO_STATUS)
                && foreground.is_some_and(|r| r.exited && r.status == HELLO_STATUS)
                && listed == 1
                && killed.is_some_and(|(n, r)| n.as_str() == "spin" && !r.exited && r.slices > 0)
                && !jobs_live(),
            "jobs: a background program ends on its own while a spinner runs beside it, a foreground run still works, and kill ends the spinner"
        );
        drop(ended);
        check!(
            frames::free_count() == frames0 && crate::heap::live_bytes() == heap0,
            "jobs: background programs give back every frame and heap byte"
        );
        // Ctrl-C (ADR-293): typed while a run is on - here as the program's read is served, with
        // a byte either side - it ends every program still running and keeps the other bytes.
        {
            use kernel_core::fs::FsError;
            struct Typing;
            impl kernel_core::progout::ProgramServices for Typing {
                fn read_object(&mut self, _: &str, _: &mut [u8]) -> Result<usize, FsError> {
                    for b in [b'a', kernel_core::shell::CTRL_C, b'b'] {
                        crate::conirq::type_byte(b);
                    }
                    Ok(0)
                }
            }
            let (frames0, heap0) = (frames::free_count(), crate::heap::live_bytes());
            let ran = match (judge(USERLAND_PROBE, t), judge(&spin, t)) {
                (Ok(p), Ok(s)) => {
                    run_programs(&[(&p, b"loop16"), (&s, b"")], &mut Typing, PROGRAM_SLICES)
                }
                _ => None,
            };
            let kept = [
                crate::conirq::take_typed(),
                crate::conirq::take_typed(),
                crate::conirq::take_typed(),
            ];
            check!(
                ran.as_deref().is_some_and(|r| r.len() == 2
                    && r.iter().all(|r| !r.exited
                        && r.terminated == Some(kernel_core::jobs::INTERRUPTED))
                    && r[1].preempted < PROGRAM_SLICES)
                    && kept == [Some(b'a'), Some(b'b'), None],
                "interrupt: Ctrl-C ends every program of a blocking run by name and keeps what else was typed"
            );
            drop(ran);
            check!(
                frames::free_count() == frames0 && crate::heap::live_bytes() == heap0,
                "interrupt: an interrupted run gives back every frame and heap byte"
            );
        }
        // The console's interrupt is not the program's time (ADR-293). It is made pending by software
        // while a read is served, so it is taken in the program that asked, not whenever a byte lands.
        {
            use kernel_core::fs::FsError;
            struct Pending(bool);
            impl kernel_core::progout::ProgramServices for Pending {
                fn read_object(&mut self, _: &str, _: &mut [u8]) -> Result<usize, FsError> {
                    if self.0 {
                        pend_console_irq();
                    }
                    Ok(0)
                }
            }
            let unspent = |pend: bool| {
                let p = judge(USERLAND_PROBE, t).ok()?;
                let r = run_program(&p, b"loop16", &mut Pending(pend), PROGRAM_SLICES)?;
                r.exited.then_some(r.slices - r.preempted)
            };
            let (quiet, typed) = (unspent(false), unspent(true));
            gicd_w32(
                GICD_ICENABLER + (crate::conirq::UART_INTID as usize / 32) * 4,
                1 << (crate::conirq::UART_INTID % 32),
            );
            check!(
                quiet.is_some() && typed > quiet,
                "interrupt: a console interrupt taken while a program runs is not charged to its budget"
            );
        }
        // Sleep (ADR-287). Time is only ever asserted from below: a loaded host makes it longer. The
        // one call that sleeps is counted apart from any slice a tick ended first.
        let (frames0, heap0) = (frames::free_count(), crate::heap::live_bytes());
        let probe = |case: &[u8]| {
            judge(USERLAND_PROBE, t).ok().and_then(|p| {
                run_program(
                    &p,
                    case,
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            })
        };
        check!(
            probe(b"nap").is_some_and(|r| r.exited
                && r.status == 1),
            "sleep: a program that sleeps is given its turn again only once the clock has passed its deadline"
        );
        check!(
            probe(b"sleepever").is_some_and(|r| !r.exited
                && r.terminated.is_none()
                && r.slices - r.preempted == 1),
            "sleep: a sleep longer than a run waits for abandons the program at once"
        );
        let (nap_job, ever_job) = match judge(USERLAND_PROBE, t) {
            Ok(p) => (
                start_program_live("nap", &p, b"nap"),
                start_program_live("ever", &p, b"sleepever"),
            ),
            Err(_) => (Err("judge"), Err("judge")),
        };
        let mut ended: Option<(u32, kernel_core::shell::ProgramRun)> = None;
        let give_up = now_ns() + BOOT_SLEEP_WAIT_NS;
        while ended.is_none() && now_ns() < give_up {
            tick_jobs_live(&mut kernel_core::progout::NoServices, &mut |id, _, run| {
                ended = Some((id, run.clone()))
            });
        }
        let asleep = jobs_asleep();
        let killed = ever_job.ok().and_then(kill_job_live);
        let woke = ended.is_some_and(|(id, r)| Ok(id) == nap_job && r.exited && r.status == 1);
        check!(
            woke
                && asleep
                && killed.is_some_and(|(_, r)| !r.exited && r.slices - r.preempted == 1)
                && !jobs_live()
                && frames::free_count() == frames0
                && crate::heap::live_bytes() == heap0,
            "sleep: a background sleeper wakes and ends, one asleep for an hour gets no turn, is killed, and everything is given back"
        );
        // No program reaches a floating-point or vector register (ADR-325). The kernel leaves a
        // canary with the unit on; a probe that exits has read or written what it must not.
        plant_canaries();
        let mut denied = true;
        for (i, code) in kernel_core::elf::fp_probes(t.machine).iter().enumerate() {
            let ran = judge(&build(t, code), t).ok().and_then(|p| {
                run_program(
                    &p,
                    b"",
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            });
            if let Some(r) = ran.as_ref().filter(|r| r.exited) {
                kprintln!("  [fp] probe {} read {:#x}", i, r.status);
            }
            denied &= ran.is_some_and(|r| !r.exited && r.terminated.is_some());
        }
        check!(
            denied,
            "fp: every floating-point or vector instruction costs only that program, which reads nothing the kernel or another left"
        );
        // No other register carries data from one program to the next (ADR-330). The kernel
        // opens what a program could use and leaves its mark; each probe says what it may see.
        plant_canaries();
        let mut clean = true;
        for (i, (expected, code)) in register_probes(probe_table()).enumerate() {
            let ran = judge(&build(t, code), t).ok().and_then(|p| {
                run_program(
                    &p,
                    b"",
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            });
            let held = ran
                .as_ref()
                .is_some_and(|r| probe_held(expected, r.exited, r.status, r.terminated.is_some()));
            if !held {
                let got = ran.as_ref().filter(|r| r.exited).map(|r| r.status);
                kprintln!("  [regs] probe {} saw {:x?}", i, got);
            }
            clean &= held;
        }
        check!(
            clean,
            "regs: no register carries data from one program to the next, and what a program may not use is refused"
        );
        if STORMS {
            let (held, frames0, heap0) = (
                supervisor().held(),
                frames::free_count(),
                crate::heap::live_bytes(),
            );
            let mut contained = 0;
            for _ in 0..16 {
                if judge(&trap, t)
                    .ok()
                    .and_then(|p| {
                        run_program(
                            &p,
                            b"",
                            &mut kernel_core::progout::NoServices,
                            PROGRAM_SLICES,
                        )
                    })
                    .is_some_and(|r| r.terminated.is_some())
                {
                    contained += 1;
                }
            }
            check!(
            contained == 16
                && supervisor().held() == held
                && frames::free_count() == frames0
                && crate::heap::live_bytes() == heap0,
            "run: sixteen faulting runs are all contained, hold no death record, and give back every frame and heap byte"
        );
        }
    }

    Ok(n)
}

/// Round trips the boot's IPC benchmark times (ADR-179).
const IPC_BENCH_ROUND_TRIPS: u64 = 1000;
