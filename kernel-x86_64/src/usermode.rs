//! Ring-3 user-mode, the capability-gated syscall boundary, and preemptive multitasking
//! (PRD P5) — the x86-64 twin of the aarch64 backend's EL0 layer (`kernel/src/usermode.rs`).
//!
//! WHY THIS MATTERS: until this layer the x86-64 kernel re-proved every invariant *in ring 0* —
//! isolation was logical, not hardware-enforced. This module makes the boundary REAL: it drops the
//! CPU to **ring 3** (unprivileged) via `iretq`, runs genuinely less-privileged instruction streams
//! in user-only pages, and lets them reach the OS through one door — an `int 0x80` trap that lands
//! in a DPL=3 IDT gate and is authorized by the **same `CapEngine`** the deterministic pipeline
//! uses. It then gives each process its **own PML4 address space** (isolation across processes, not
//! just ring-3-vs-ring-0) and finally **context-switches** between ring-3 tasks — cooperatively
//! (tasks `SYS_YIELD`) and PREEMPTIVELY (the 8254 PIT's IRQ0, taken in ring 3, preempts a
//! non-yielding task and the round-robin scheduler switches it).
//!
//! ONE TRAP PATH (save-first). Every ring3->ring0 entry (`int 0x80`, timer IRQ) saves the FULL
//! register file into the running task's `TrapFrame` — pointed at by `CURRENT_FRAME` — BEFORE
//! touching anything, then dispatches. `resume_frame` restores a whole frame and `iretq`s, so a
//! task resumes *after* its trap; the same primitive starts a fresh task and resumes a preempted
//! one. `resume_return` restores the scheduler's callee-saved context (`KERNEL_CTX`) and returns to
//! it. This unification means the capability/isolation invariants and the scheduler run one path.
//!
//! ISOLATION, HONESTLY (advisor): aarch64 has separate "lower-EL" vectors, so an IRQ taken in EL1
//! never reaches the EL0 handler. x86 has ONE IDT entry per vector regardless of source ring, so
//! the discipline that replaces the vector split is: the kernel runs with **IF=0** for the whole
//! suite; only a ring-3 task's `RFLAGS` sets IF, so a timer IRQ is delivered *only* while a task
//! runs. The entries additionally fail closed if a saved `CS` shows ring 0 (would-be corruption).
//! And the ring-3 isolation proof reads a page WE mapped supervisor-only (not an OVMF-dependent
//! kernel address), so the `#PF` is guaranteed rather than a bet on firmware's U/S bits.
//!
//! Contract-honest (ADR-010): every line executes under QEMU and is asserted by `selftest()`; an
//! *unexpected* fault stays fatal, and the preemption test's loops are *bounded* so a dead timer
//! fails cleanly rather than hanging. Requires the frame allocator + live paging (both up by now).

use crate::spine::{CapEngine, CapToken, Constraints, Decision, Scope, Store, Target};
use crate::{frames, gdt, idt, vm};
use alloc::vec::Vec;
use core::ptr::{addr_of, addr_of_mut};
// REQ-KERN-005: the x86-64 target DRIVES the shared arch-independent scheduling policy from
// kernel-core rather than hand-rolling its own rotation — kernel-core decides which task runs next;
// this module performs only the context-switch MECHANISM (resume_frame + CR3 address-space switch).
use kernel_core::frameown::Owner;
use kernel_core::sched::{RoundRobin, TaskId, TaskState};
use kernel_core::syscall::{
    pack_process_info, Syscall, SYS_BRK, SYS_CLOCK, SYS_EMIT, SYS_EXIT, SYS_FS_LIST, SYS_FS_READ,
    SYS_FS_WRITE, SYS_NET_ACCEPT, SYS_NET_CONNECT, SYS_NET_LISTEN, SYS_NET_RECV, SYS_NET_SEND,
    SYS_POLL_INPUT, SYS_PRESENT, SYS_PROCESS_INFO, SYS_READ_INPUT, SYS_RECV, SYS_REGCHECK,
    SYS_SEND, SYS_SLEEP, SYS_UDP_RECV, SYS_UDP_SEND, SYS_WRITE_CONSOLE, SYS_YIELD,
};
// REQ-IPC-008: the shared grant-table is the arch-independent authority/lifecycle layer over a
// shared-memory region; THIS target's PML4 `vm.rs` performs the real page mapping into each space.
use kernel_core::grant::{GrantTable, ShareMode};
// REQ-IPC-009/010: shared priority-inheritance scheduler for the blocking-IPC dispatch decision.
use kernel_core::priosched::{Endpoint, Priority, PriorityScheduler};

core::arch::global_asm!(
    r#"
.section .text

// ---- resume_frame(frame: *mut TrapFrame /* rdi */) -------------------------------------------
// Save the scheduler's callee-saved context into KERNEL_CTX so a trap can return to it, publish the
// frame in CURRENT_FRAME (so an entry saves back into it), build an iretq frame from *frame, load
// the whole register file, and iretq to ring 3. Starts a fresh task and resumes a yielded/preempted
// one identically.
.equ CR0_NO_FPU, (1 << 3) | (1 << 1)   // TS and MP
.global resume_frame
resume_frame:
    // CR0.TS and MP: every x87, MMX, SSE or AVX instruction in ring 3 raises #NM (ADR-325). Only
    // ring 0 can clear them, and the kernel is built without any such instruction.
    mov     rax, cr0
    or      rax, CR0_NO_FPU
    mov     cr0, rax
    // Null data selectors: what one program loads, the next must not read (ADR-330).
    xor     eax, eax
    mov     ds, ax
    mov     es, ax
    mov     fs, ax
    mov     gs, ax
    lea     rax, [rip + KERNEL_CTX]
    mov     [rax + 0], rbx
    mov     [rax + 8], rbp
    mov     [rax + 16], r12
    mov     [rax + 24], r13
    mov     [rax + 32], r14
    mov     [rax + 40], r15
    mov     [rax + 48], rsp          // scheduler rsp (points at resume_frame's return addr)
    lea     rax, [rip + CURRENT_FRAME]
    mov     [rax], rdi               // current frame ptr for the entry's save-first
    // build the iretq frame: push SS, RSP, RFLAGS, CS, RIP (reverse of pop order)
    mov     rax, [rdi + 152]
    push    rax                      // SS
    mov     rax, [rdi + 144]
    push    rax                      // RSP
    mov     rax, [rdi + 136]
    push    rax                      // RFLAGS
    mov     rax, [rdi + 128]
    push    rax                      // CS
    mov     rax, [rdi + 120]
    push    rax                      // RIP
    // load the general-purpose register file (rdi loaded last — it holds the frame base)
    mov     rbx, [rdi + 8]
    mov     rcx, [rdi + 16]
    mov     rdx, [rdi + 24]
    mov     rsi, [rdi + 32]
    mov     rbp, [rdi + 48]
    mov     r8,  [rdi + 56]
    mov     r9,  [rdi + 64]
    mov     r10, [rdi + 72]
    mov     r11, [rdi + 80]
    mov     r12, [rdi + 88]
    mov     r13, [rdi + 96]
    mov     r14, [rdi + 104]
    mov     r15, [rdi + 112]
    mov     rax, [rdi + 0]
    mov     rdi, [rdi + 40]
    iretq

// ---- resume_return: restore KERNEL_CTX and RET to the caller of resume_frame -----------------
.global resume_return
resume_return:
    lea     rax, [rip + KERNEL_CTX]
    mov     rbx, [rax + 0]
    mov     rbp, [rax + 8]
    mov     r12, [rax + 16]
    mov     r13, [rax + 24]
    mov     r14, [rax + 32]
    mov     r15, [rax + 40]
    mov     rsp, [rax + 48]
    ret

// ---- SAVE-FIRST macro: stash the full register file of the trapping task into CURRENT_FRAME ----
// On entry the CPU has switched to RSP0 and pushed [SS][RSP][RFLAGS][CS][RIP] (no error code for an
// int gate / hardware IRQ). Leaves rbx = frame base, rsp = the CPU frame. Fails closed if the trap
// came from ring 0 (saved CS.RPL != 3) — the x86 stand-in for aarch64's lower-EL vector split.
.macro save_frame
    cld                              // ring 3 may have set DF (ADR-330)
    push    rax                      // scratch A
    push    rbx                      // scratch B
    lea     rax, [rip + CURRENT_FRAME]
    mov     rbx, [rax]               // rbx = *mut TrapFrame
    mov     [rbx + 16], rcx
    mov     [rbx + 24], rdx
    mov     [rbx + 32], rsi
    mov     [rbx + 40], rdi
    mov     [rbx + 48], rbp
    mov     [rbx + 56], r8
    mov     [rbx + 64], r9
    mov     [rbx + 72], r10
    mov     [rbx + 80], r11
    mov     [rbx + 88], r12
    mov     [rbx + 96], r13
    mov     [rbx + 104], r14
    mov     [rbx + 112], r15
    mov     rax, [rsp + 0]           // original rbx
    mov     [rbx + 8], rax
    mov     rax, [rsp + 8]           // original rax
    mov     [rbx + 0], rax
    add     rsp, 16                  // drop the two scratch words; rsp -> CPU iretq frame
    mov     rax, [rsp + 0]
    mov     [rbx + 120], rax         // RIP
    mov     rax, [rsp + 8]
    mov     [rbx + 128], rax         // CS
    mov     rax, [rsp + 16]
    mov     [rbx + 136], rax         // RFLAGS
    mov     rax, [rsp + 24]
    mov     [rbx + 144], rax         // RSP
    mov     rax, [rsp + 32]
    mov     [rbx + 152], rax         // SS
    mov     rax, [rbx + 128]
    and     rax, 3
    cmp     rax, 3
    jne     from_ring0_fatal
.endm

// ---- isr_syscall_entry (int 0x80, DPL=3): dispatch x86_syscall(num = rax, arg = rdi) ----------
.global isr_syscall_entry
isr_syscall_entry:
    save_frame
    mov     rdi, [rbx + 0]           // num  = saved rax
    mov     rsi, [rbx + 40]          // arg  = saved rdi
    mov     rdx, [rbx + 32]          // arg2 = saved rsi (ADR-204: a length)
    mov     rcx, [rbx + 24]          // arg3 = saved rdx (ADR-207)
    mov     r8,  [rbx + 72]          // arg4 = saved r10 (ADR-207)
    and     rsp, -16                 // 16-align before a System V call
    call    x86_syscall
    mov     [rbx + 0], rax           // return value -> saved RAX, restored by resume_frame
    jmp     resume_return

// ---- isr_timer_entry (IRQ0): acknowledge + mark preempted, then resume the scheduler ----------
.global isr_timer_entry
isr_timer_entry:
    save_frame
    and     rsp, -16
    call    x86_irq
    jmp     resume_return

// ---- isr_pf_entry (#PF): the faulting task is abandoned; hand CR2 to the armed-isolation check --
// #PF pushes an error code then the frame; we neither save nor unwind that stack (resume_return
// restores rsp from KERNEL_CTX), so we just read CR2 and dispatch.
.global isr_pf_entry
isr_pf_entry:
    cld
    mov     rdi, cr2
    and     rsp, -16
    call    x86_page_fault
    jmp     resume_return

// ---- isr_ud_entry (#UD, vector 6): an ILLEGAL INSTRUCTION executed in ring 3 -------------------
// ALET-P1-011: the fault CLASSIFIER was already swept exhaustively on the host; what was missing was
// an attack on the ENTRY path itself — a real ring-3 #UD, contained the way the isolation trials are.
// #UD pushes no error code, so the full save-first macro applies and the frame is preserved for the
// dispatcher to read (which is what makes the RIP report meaningful rather than guessed).
.global isr_ud_entry
isr_ud_entry:
    save_frame
    mov     rdi, [rbx + 120]         // faulting RIP, from the frame we just saved
    and     rsp, -16
    call    x86_undefined_opcode
    jmp     resume_return

// ---- isr_gp_entry (#GP, vector 13): a PRIVILEGED instruction executed in ring 3 ----------------
// #GP pushes an ERROR CODE ahead of the iretq frame, so `save_frame`'s offsets do not apply — using
// it here would read the error code as RIP and every field after it would be shifted. Like
// `isr_pf_entry`, this entry saves nothing and unwinds nothing (resume_return restores rsp from
// KERNEL_CTX); it passes the error code, which is the datum that says WHAT was refused.
.global isr_gp_entry
isr_gp_entry:
    cld
    mov     rdi, [rsp + 0]           // error code (selector index, or 0 for a non-selector #GP)
    and     rsp, -16
    call    x86_general_protection
    jmp     resume_return

// ---- the other ring-3 exceptions (ADR-202) -------------------------------------------------------
// A ring-3 task can raise more than #UD, #GP and #PF: a divide by zero (#DE), `icebp` (#DB), an x87
// or SIMD fault (#NM, #MF, #XM), a bad segment load (#TS, #NP, #SS), an alignment check (#AC). Each
// is the task's own fault. Vectors WITHOUT an error code save the frame (which also fails closed on a
// ring-0 arrival); vectors WITH one test the saved CS the CPU pushed after the error code, and a
// ring-0 arrival is the kernel's own bug: fatal.
.macro ring3_noerr name, vec
.global \name
\name:
    save_frame
    mov     edi, \vec
    and     rsp, -16
    call    x86_ring3_exception
    jmp     resume_return
.endm
.macro ring3_err name, vec
.global \name
\name:
    test    byte ptr [rsp + 16], 3   // saved CS (after the error code and RIP): its RPL
    jz      from_ring0_fatal
    cld
    mov     edi, \vec
    and     rsp, -16
    call    x86_ring3_exception
    jmp     resume_return
.endm
ring3_noerr isr_de_entry, 0
ring3_noerr isr_db_entry, 1
ring3_noerr isr_nm_entry, 7
ring3_err   isr_ts_entry, 10
ring3_err   isr_np_entry, 11
ring3_err   isr_ss_entry, 12
ring3_noerr isr_mf_entry, 16
ring3_err   isr_ac_entry, 17
ring3_noerr isr_xm_entry, 19

// A trap arrived from ring 0 (should be impossible: the kernel runs IF=0). Fail closed.
from_ring0_fatal:
    mov     edi, 111
    and     rsp, -16
    call    usermode_fatal
    ud2

// ---- ring-3 stubs -----------------------------------------------------------------------------
// Assembler-encoded (no hand-hex), position-independent (only int/jmp-rel/reg-rel). Copied verbatim
// into a user code page and executed at USER_CODE_VA. Magic/counters are primed via the initial
// TrapFrame registers, so ONE stub serves every task.

// One syscall then park. Number in rax, arg in rdi (both primed by the frame).
.global stub_syscall_start
stub_syscall_start:
    int     0x80
10: jmp     10b
.global stub_syscall_end
stub_syscall_end:

// Read the address handed in rdi, then park. If rdi is unreadable the read faults first.
.global stub_read_start
stub_read_start:
    mov     rcx, [rdi]
11: jmp     11b
.global stub_read_end
stub_read_end:

// Read [rdi], then syscall (rax primed), then park. A successful syscall proves the read landed.
.global stub_read_syscall_start
stub_read_syscall_start:
    mov     rcx, [rdi]
    int     0x80
12: jmp     12b
.global stub_read_syscall_end
stub_read_syscall_end:

// Cooperative task: replay rbx (the frame-primed magic) into the syscall arg before each of three
// yields and one exit. rbx is NEVER written here, so a task presenting its own magic each slice
// proves the whole register file rides through every context switch.
.global stub_coop_start
stub_coop_start:
    mov     eax, 2                   // SYS_YIELD
    mov     rdi, rbx
    int     0x80
    mov     eax, 2
    mov     rdi, rbx
    int     0x80
    mov     eax, 2
    mov     rdi, rbx
    int     0x80
    mov     eax, 3                   // SYS_EXIT
    mov     rdi, rbx
    int     0x80
13: jmp     13b
.global stub_coop_end
stub_coop_end:

// Preemption task: a tight loop incrementing rbx (progress) while draining rcx (a bounded
// fallback). If rcx ever hits zero the task self-exits, so a NEVER-FIRING timer fails cleanly
// instead of hanging. A working timer preempts long before rcx drains.
.global stub_spin_start
stub_spin_start:
14: inc     rbx
    dec     rcx
    jnz     14b
    mov     eax, 3                   // SYS_EXIT
    mov     rdi, rbx
    int     0x80
15: jmp     15b
.global stub_spin_end
stub_spin_end:

// Blocking-IPC receiver: recv (blocks on empty; the kernel delivers the body into rdi on wake), then
// EXIT carrying rdi as the arg — so the received body is reported back through sched_report. `mov eax`
// does not touch rdi, so the delivered body survives to the exit syscall.
.global stub_recv_exit_start
stub_recv_exit_start:
    mov     eax, 5                   // SYS_RECV
    int     0x80
    mov     eax, 3                   // SYS_EXIT (rdi unchanged = delivered body)
    int     0x80
16: jmp     16b
.global stub_recv_exit_end
stub_recv_exit_end:

// Read-only process-info syscall, then EXIT carrying returned rdi.
.global stub_process_info_exit_start
stub_process_info_exit_start:
    mov     eax, 7                   // SYS_PROCESS_INFO
    int     0x80
    mov     rdi, rax                 // SYS_EXIT takes its report value in rdi
    mov     eax, 3                   // SYS_EXIT (rdi = packed counters)
    int     0x80
17: jmp     17b
.global stub_process_info_exit_end
stub_process_info_exit_end:

// ---- adversarial ring-3 entry stubs (ALET-P1-011) ---------------------------------------------
// These do not ask the kernel for anything. They ATTACK the entry paths: one executes an
// instruction that does not exist, the other an instruction ring 3 is not allowed to execute. Each
// must land in its own vector, be classified, and be contained by the supervisor — with the machine
// still running afterwards. Nothing here is a syscall, so nothing here is cooperative.

// An instruction that is architecturally guaranteed to be undefined: #UD, vector 6.
.global stub_ud_start
stub_ud_start:
    ud2
20: jmp     20b
.global stub_ud_end
stub_ud_end:

// `hlt` is privileged (CPL must be 0), so executing it at CPL 3 raises #GP(0). Chosen over `cli`
// because `cli`'s outcome depends on RFLAGS.IOPL, and an invariant that changes meaning with a
// flag the test also sets is not an invariant.
.global stub_gp_start
stub_gp_start:
    hlt
21: jmp     21b
.global stub_gp_end
stub_gp_end:

// ---- register round-trip stub (ALET-P1-009, the `fuzz` half) ----------------------------------
// The static half of ALET-P1-009 pins the TrapFrame's SIZE and OFFSETS with const-asserts. What
// that cannot prove is that the trap ASSEMBLY moves each register to the offset it names: a
// save/restore pair that consistently swaps two registers satisfies every offset assert and is
// still wrong. So: the frame is primed with 15 distinct sentinels, the stub takes a trap
// IMMEDIATELY (touching nothing), the kernel compares all 15 saved slots against the sentinels, and
// the stub then re-presents the register file so the RESTORE direction is proved too.
//
// `int 0x80` first — before any instruction of our own — so what the kernel sees is exactly what
// `resume_frame` loaded. Then a second syscall reports whether every register survived the
// round trip, computed BY THE STUB from its own registers.
.global stub_regfuzz_start
stub_regfuzz_start:
    int     0x80                     // #1: SYS_REGCHECK — kernel inspects the saved file
    int     0x80                     // #2: kernel primed rax/rdi for the verdict call
22: jmp     22b
.global stub_regfuzz_end
stub_regfuzz_end:
"#
);

// NOTE: `x86_64-unknown-uefi` makes `extern "C"` the Microsoft x64 ABI (args in RCX/RDX/R8/R9). Our
// hand-written trap assembly uses the System V ABI (arg0 in RDI, arg1 in RSI), so every function on
// the asm boundary is declared `sysv64` — otherwise `resume_frame` would read its frame pointer
// from the wrong register.
extern "sysv64" {
    /// Restore a full `TrapFrame` and `iretq` to ring 3; returns (via `resume_return`) when the
    /// task traps back and the handler resumes the caller.
    fn resume_frame(frame: *mut TrapFrame);
    static isr_syscall_entry: u8;
    static isr_timer_entry: u8;
    static isr_pf_entry: u8;
    static stub_syscall_start: u8;
    static stub_syscall_end: u8;
    static stub_read_start: u8;
    static stub_read_end: u8;
    static stub_read_syscall_start: u8;
    static stub_read_syscall_end: u8;
    static stub_coop_start: u8;
    static stub_coop_end: u8;
    static stub_spin_start: u8;
    static stub_spin_end: u8;
    static stub_recv_exit_start: u8;
    static stub_recv_exit_end: u8;
    static stub_process_info_exit_start: u8;
    static stub_process_info_exit_end: u8;
    static isr_ud_entry: u8;
    static isr_gp_entry: u8;
    static isr_de_entry: u8;
    static isr_db_entry: u8;
    static isr_nm_entry: u8;
    static isr_ts_entry: u8;
    static isr_np_entry: u8;
    static isr_ss_entry: u8;
    static isr_mf_entry: u8;
    static isr_ac_entry: u8;
    static isr_xm_entry: u8;
    static stub_ud_start: u8;
    static stub_ud_end: u8;
    static stub_gp_start: u8;
    static stub_gp_end: u8;
    static stub_regfuzz_start: u8;
    static stub_regfuzz_end: u8;
}

/// The running task's frame, published by `resume_frame` and saved into by every entry. One
/// excursion is ever in flight (single-core, no preemption of the kernel), so one slot.
#[no_mangle]
#[used]
static mut CURRENT_FRAME: u64 = 0;

/// The scheduler's callee-saved context (rbx, rbp, r12–r15, rsp) stashed by `resume_frame` and
/// restored by `resume_return`. One resume is ever in flight, so one slot.
#[no_mangle]
#[used]
static mut KERNEL_CTX: [u64; 7] = [0; 7];

// Register slot indices into `TrapFrame::regs` (byte offset = index * 8). The trap assembly
// hard-codes these offsets; the `const _` block below fails the build if the layout drifts.
const RAX: usize = 0;
const RBX: usize = 1;
const RCX: usize = 2;
const RSI: usize = 4;
const RDI: usize = 5;

/// A full ring-3 register context. `#[repr(C)]` fixes the byte offsets the trap asm hard-codes.
#[repr(C)]
#[derive(Clone, Copy)]
struct TrapFrame {
    regs: [u64; 15], // rax,rbx,rcx,rdx,rsi,rdi,rbp,r8..r15 (offsets 0..112)
    rip: u64,        // 120
    cs: u64,         // 128
    rflags: u64,     // 136
    rsp: u64,        // 144
    ss: u64,         // 152
}

// The assembly above addresses this frame with LITERAL byte offsets (`[rdi + 152]` …), which no
// compiler checks — the manual-ABI hazard ALET-P1-009 names. These asserts are the check: every offset
// the asm uses appears here, so changing a field's type or order fails the BUILD rather than corrupting
// a register file at the next trap. Kept exhaustive on purpose, including the register slots, because a
// partial assert set is what makes the remaining literals look verified when they are not.
const _: () = {
    assert!(core::mem::size_of::<TrapFrame>() == 160);
    assert!(core::mem::align_of::<TrapFrame>() == 8);
    // The register array must start at 0 and be 15 contiguous 8-byte slots: the asm's `[rdi + 0]`
    // through `[rdi + 112]`.
    assert!(core::mem::offset_of!(TrapFrame, regs) == 0);
    assert!(core::mem::size_of::<[u64; 15]>() == 120);
    // The named register indices the Rust side uses must agree with those slots.
    assert!(RAX == 0 && RBX == 1 && RCX == 2 && RDI == 5);
    // Every literal the asm uses for the iretq frame.
    assert!(core::mem::offset_of!(TrapFrame, rip) == 120);
    assert!(core::mem::offset_of!(TrapFrame, cs) == 128);
    assert!(core::mem::offset_of!(TrapFrame, rflags) == 136);
    assert!(core::mem::offset_of!(TrapFrame, rsp) == 144);
    assert!(core::mem::offset_of!(TrapFrame, ss) == 152);
    // …and nothing hides past the last one: the frame is exactly the fields the asm knows about.
    assert!(core::mem::offset_of!(TrapFrame, ss) + 8 == core::mem::size_of::<TrapFrame>());
};

/// RFLAGS bit 1 is reserved and must read 1. IF (bit 9) gates interrupt delivery in ring 3.
const RFLAGS_COOP: u64 = 0x0000_0002; // IF clear — cooperative / one-shot tasks (no preemption)
const RFLAGS_IF: u64 = 0x0000_0202; // IF set — preemptible tasks (the timer IRQ is delivered)

impl TrapFrame {
    const fn zeroed() -> Self {
        TrapFrame {
            regs: [0; 15],
            rip: 0,
            cs: 0,
            rflags: 0,
            rsp: 0,
            ss: 0,
        }
    }
    /// A fresh ring-3 task frame: entry RIP, user stack top, ring-3 selectors (RPL forced to 3).
    fn new_user(entry: u64, sp: u64, rflags: u64) -> Self {
        let sel = gdt::selectors();
        let mut f = Self::zeroed();
        f.rip = entry;
        f.rsp = sp;
        f.cs = (sel.user_code.0 | 3) as u64;
        f.ss = (sel.user_data.0 | 3) as u64;
        f.rflags = rflags;
        f
    }
}

// Capability-secure kernel IPC (gap register Issue 2): send/receive a message body through the
// kernel endpoint, each authorized by the same `CapEngine` (`ipc.send` / `ipc.recv`).
// ALET-P1-009 (`fuzz` half): the trapping task asks the kernel to compare its ENTIRE saved
// register file against the sentinels the frame was primed with. Not a real OS service — a
// deliberate probe of the trap assembly, and the only syscall whose implementation reads the
// `TrapFrame` rather than its two dispatched arguments. (A section note, kept as a plain comment:
// as doc comments they were attributed to the sentinel constant below.)
/// The sentinel a register-fuzz frame carries in `regs[i]`.
///
/// Distinct per index, and none of them a small integer or a plausible address: a bug that zeroes a
/// slot, leaves a stale kernel pointer, or copies the neighbouring register is caught by VALUE, not
/// by luck. `regs[RAX]` is the exception — it must be the syscall number for the trap to dispatch
/// at all — and `SYS_REGCHECK` is distinct from every other sentinel, so the property still holds.
const fn regfuzz_sentinel(i: usize) -> u64 {
    if i == RAX {
        SYS_REGCHECK
    } else {
        0xC0DE_FACE_0000_0000 | ((i as u64) << 8) | (0xA0 | i as u64)
    }
}

/// How many times the register file was checked, and the first slot that did not match (as
/// `index + 1`, so 0 means "nothing mismatched"). Two checks run: one on the way IN (proving the
/// save direction) and one after a full resume (proving the restore direction).
static mut REGFUZZ_CHECKS: u32 = 0;
static mut REGFUZZ_MISMATCH: u32 = 0;
/// Non-register frame fields the second check also requires: CS/SS still name ring 3, RFLAGS still
/// has the reserved bit 1 set, and RSP is still inside the user stack page.
static mut REGFUZZ_FRAME_SANE: bool = false;

/// User virtual addresses — the 1..2 GiB region (`vm::USER_REGION_PDPT_INDEX`). BELOW 4 GiB because
/// QEMU/OVMF enforce the ring-3 code segment's 4 GiB limit on the `iret` target; `build_space`
/// privatizes this 1 GiB region per process so mappings here are genuinely isolated.
const USER_CODE_VA: u64 = 0x4000_0000;
const USER_STACK_VA: u64 = USER_CODE_VA + 0x1000;
const USER_STACK_TOP: u64 = USER_STACK_VA + 0x1000;
/// A per-process private data page for the cross-process isolation test.
const VA_P: u64 = USER_CODE_VA + 0x3000;
/// A supervisor-only (no USER bit) page a ring-3 read must fault on — the isolation proof.
const VA_SUP: u64 = USER_CODE_VA + 0x5000;

/// Countdown preloaded into the spin task's rcx: large enough that a working 100 Hz timer preempts
/// before it drains, small enough that a BROKEN timer drains it (task self-exits) within the VM
/// watchdog. Not correctness-critical — mirrors the aarch64 bound.
const SPIN_COUNTDOWN: u64 = 0x2000_0000;

/// Bring-up gate (advisor): while `true`, run only the core round-trip invariants (1–2) so a
/// boot-or-die smoke test yields a legible pass before the full suite is enabled. Flip to `false`
/// to run all ten.
const BRINGUP_CORE_ONLY: bool = false;

// ---------------------------------------------------------------------------
// One-shot trial state (capability + isolation invariants) — reached by the Rust dispatchers.
// ---------------------------------------------------------------------------

struct Trial {
    engine: CapEngine,
    store: Store,
    caps: Vec<CapToken>,
    action: &'static str,
    /// When set, a `#PF` at `expect_fault_va` is the *expected* isolation test, not a fatal bug.
    armed: bool,
    expect_fault_va: u64,
    // outcomes, read back after the excursion returns
    allowed: bool,
    isolation_held: bool,
    fault_va: u64,
}

static mut CURRENT: Option<Trial> = None;
static mut PROCESS_INFO_RESULT: u64 = u64::MAX;

/// The task supervisor (REQ-REL-002, ADR-042). An UNEXPECTED ring-3 fault used to end the boot; now it
/// terminates that task and the system continues, which is what a supervisor is for.
static mut SUPERVISOR: kernel_core::supervisor::Supervisor =
    kernel_core::supervisor::Supervisor::new();
/// The id the supervisor knows the running excursion by. One excursion runs at a time here, so a counter
/// is enough — a real scheduler would carry the id in the TCB.
static mut CURRENT_TASK: u64 = 0;

/// Read-only view of the supervisor, for the boot invariants.
///
/// SAFETY: single-threaded, IF=0 for the whole user-mode suite; no concurrent access exists.
pub fn supervisor() -> &'static kernel_core::supervisor::Supervisor {
    unsafe { &*addr_of!(SUPERVISOR) }
}

/// SAFETY: single-threaded; `CURRENT` is set immediately before an excursion and mutated only by
/// the dispatcher that excursion drives. No concurrent access exists.
#[inline]
fn current() -> Option<&'static mut Trial> {
    unsafe { (*addr_of_mut!(CURRENT)).as_mut() }
}

/// Kernel IPC endpoint (single-slot mailbox). A `SYS_SEND` deposits a body; a `SYS_RECV` drains it.
/// Sender and receiver run in SEPARATE PML4 spaces, so the body travels only through this kernel
/// object — never shared user memory.
static mut ENDPOINT: Option<u64> = None;
/// The body the most recent authorized `SYS_RECV` drained.
static mut IPC_RECEIVED: u64 = 0;
// Blocking IPC (REQ-IPC-010): when set (only during run_blocking_ipc/run_priority_ipc), an authorized
// SYS_RECV on an empty endpoint records that the caller must BLOCK instead of returning fail-value;
// the scheduler deschedules it until a SYS_SEND wakes it. Default off ⇒ run_ipc semantics untouched.
static mut IPC_BLOCK_MODE: bool = false;
static mut IPC_RECV_BLOCKED: bool = false;

// ---------------------------------------------------------------------------
// Scheduler state (multitasking invariants).
// ---------------------------------------------------------------------------

struct SchedState {
    last_magic: u64,
    exited: bool,
    /// Set by the timer entry: the task was involuntarily preempted (not a yield/exit).
    preempted: bool,
}
static mut SCHED: SchedState = SchedState {
    last_magic: 0,
    exited: false,
    preempted: false,
};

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

// ---------------------------------------------------------------------------
// Rust dispatchers, called from the assembly entries.
// ---------------------------------------------------------------------------

/// The capability-gated syscall AND the scheduler hooks, over one path.
#[no_mangle]
pub extern "sysv64" fn x86_syscall(num: u64, arg: u64, arg2: u64, arg3: u64, arg4: u64) -> u64 {
    if Syscall::decode(num).is_none() {
        return u64::MAX;
    }
    match num {
        SYS_FS_READ | SYS_FS_WRITE | SYS_FS_LIST | SYS_NET_CONNECT | SYS_NET_SEND
        | SYS_NET_RECV | SYS_NET_LISTEN | SYS_NET_ACCEPT | SYS_UDP_SEND | SYS_UDP_RECV
        | SYS_READ_INPUT => {
            // Admitted here, served by the run loop once the program is off the CPU (ADR-207):
            // rdi, rsi, rdx, r10 = name, name length, buffer, buffer length.
            // SAFETY: single-threaded (IF=0 on the kernel side); the grant and the pending slot
            // belong to the program running now.
            unsafe {
                match kernel_core::progout::admit_fs(
                    num,
                    (*addr_of!(PROGRAM_GRANT)).as_ref(),
                    [arg, arg2, arg3, arg4],
                    *addr_of!(PROGRAM_WINDOW_NOW),
                ) {
                    Some(req) => {
                        *addr_of_mut!(PENDING_FS) = Some(req);
                        0
                    }
                    None => u64::MAX,
                }
            }
        }
        SYS_CLOCK => {
            use crate::hal::{ActiveHal, Hal};
            // The machine's monotonic clock (ADR-222), answered here: a read of the HPET or TSC
            // counter touches nothing of the program's, and is safe with IF=0.
            ActiveHal::ticks_to_ns(ActiveHal::timer_ticks())
        }
        SYS_SLEEP => {
            // The turn ends here; the run loop records the sleep on the program's slot (ADR-287).
            // SAFETY: single-threaded (IF=0 on the kernel side); the pending slot belongs to the
            // program running now.
            unsafe { *addr_of_mut!(PENDING_SLEEP) = Some(arg) };
            0
        }
        SYS_BRK => {
            // A query is answered here; growth is mapped by the run loop, which holds the
            // program's frames (ADR-230). SAFETY: single-threaded (IF=0 on the kernel side); the
            // window and the pending slot belong to the program running now.
            unsafe {
                match kernel_core::progout::admit_brk(*addr_of!(PROGRAM_WINDOW_NOW), arg) {
                    Some(kernel_core::progout::Brk::Now(top)) => top,
                    Some(kernel_core::progout::Brk::Grow(pages)) => {
                        *addr_of_mut!(PENDING_BRK) = Some(pages);
                        0
                    }
                    None => u64::MAX,
                }
            }
        }
        SYS_POLL_INPUT => {
            // Admitted here, answered by the run loop from the program's window (ADR-216).
            // SAFETY: single-threaded (IF=0 on the kernel side); the grant and the pending flag
            // belong to the program running now.
            unsafe {
                if kernel_core::progout::admit_poll((*addr_of!(PROGRAM_GRANT)).as_ref()) {
                    *addr_of_mut!(PENDING_POLL) = true;
                    0
                } else {
                    u64::MAX
                }
            }
        }
        SYS_PRESENT => {
            // Admitted here, served by the run loop once the program is off the CPU (ADR-215):
            // rdi, rsi, rdx = buffer, width, height.
            // SAFETY: single-threaded (IF=0 on the kernel side); the grant and the pending slot
            // belong to the program running now.
            unsafe {
                match kernel_core::progout::admit_present(
                    (*addr_of!(PROGRAM_GRANT)).as_ref(),
                    arg,
                    arg2,
                    arg3,
                    *addr_of!(PROGRAM_WINDOW_NOW),
                ) {
                    Some(req) => {
                        *addr_of_mut!(PENDING_PRESENT) = Some(req);
                        0
                    }
                    None => u64::MAX,
                }
            }
        }
        SYS_WRITE_CONSOLE => {
            #[allow(clippy::let_unit_value)]
            let () = PROGRAM_WINDOW;
            // SAFETY: single-threaded (IF=0 on the kernel side); the grant and sink belong to the
            // program running now.
            unsafe {
                kernel_core::progout::serve_write(
                    (*addr_of!(PROGRAM_GRANT)).as_ref(),
                    &mut *addr_of_mut!(PROGRAM_OUT),
                    arg,
                    arg2,
                    USER_CODE_VA,
                    (*addr_of!(PROGRAM_WINDOW_NOW)).end(),
                    // SAFETY: the range lies inside the program's window, which IS its two mapped
                    // pages (asserted at `PROGRAM_WINDOW`), and this trap runs under its CR3. The
                    // CPU this kernel is qualified on has no SMAP, so ring 0 may read user pages.
                    |r| core::slice::from_raw_parts(r.addr() as *const u8, r.len()),
                )
            }
        }
        SYS_EMIT => {
            let t = match current() {
                Some(t) => t,
                None => return u64::MAX,
            };
            match t.engine.evaluate(t.action, &Target::default(), &t.caps) {
                Decision::Allow => {
                    t.store.record_event(t.action, "ring3-process");
                    t.allowed = true;
                    0
                }
                _ => {
                    t.allowed = false;
                    u64::MAX
                }
            }
        }
        // ALET-P1-009 (`fuzz` half). Reads the SAVED frame, not the two dispatched arguments: the
        // whole question is whether the trap assembly put every register where the const-asserts
        // say it did.
        SYS_REGCHECK => {
            // SAFETY: single-threaded, IF=0. `CURRENT_FRAME` was published by `resume_frame` and
            // written by `save_frame` on the way in, so it points at the live, fully-saved frame.
            unsafe {
                let fp = *addr_of!(CURRENT_FRAME) as *const TrapFrame;
                if fp.is_null() {
                    return u64::MAX;
                }
                let f = &*fp;
                let mut mismatch = 0u32;
                for i in 0..15 {
                    if f.regs[i] != regfuzz_sentinel(i) {
                        mismatch = i as u32 + 1;
                        break;
                    }
                }
                // Report only the FIRST mismatch across both checks: a later clean pass must not
                // erase an earlier failure, or the second check would launder the first.
                if mismatch != 0 && *addr_of!(REGFUZZ_MISMATCH) == 0 {
                    *addr_of_mut!(REGFUZZ_MISMATCH) = mismatch;
                }
                *addr_of_mut!(REGFUZZ_CHECKS) += 1;
                // The non-register half of the frame, checked on every pass: still ring 3, RFLAGS
                // still architecturally valid, RSP still inside the one stack page we mapped. A
                // save that corrupted these would return to ring 0 or to nowhere.
                let sane = (f.cs & 3) == 3
                    && (f.ss & 3) == 3
                    && (f.rflags & (1 << 1)) != 0
                    && f.rsp > USER_STACK_VA
                    && f.rsp <= USER_STACK_TOP;
                *addr_of_mut!(REGFUZZ_FRAME_SANE) = sane;
            }
            // Echo the call number back, and do it deliberately: the return value lands in the
            // task's `rax`, and `rax`'s sentinel IS `SYS_REGCHECK` (see `regfuzz_sentinel`). This
            // syscall exists to be issued TWICE from the same unmodified register file — once on the
            // way in, proving the save direction, and once after a full resume, proving the restore
            // direction — so a conventional `0` here would overwrite the one register the second call
            // needs in order to *be* a second call. It did exactly that: the stub's second
            // `int 0x80` dispatched syscall 0, the check count stuck at 1, and the restore half of
            // ALET-P1-009 was never actually exercised on this target.
            SYS_REGCHECK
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
            let t = match current() {
                Some(t) => t,
                None => return u64::MAX,
            };
            match t.engine.evaluate(t.action, &Target::default(), &t.caps) {
                Decision::Allow => {
                    t.allowed = true;
                    // SAFETY: single-threaded; only the running task's trap touches the endpoint.
                    match unsafe { (*addr_of_mut!(ENDPOINT)).take() } {
                        Some(body) => {
                            unsafe { *addr_of_mut!(IPC_RECEIVED) = body };
                            body
                        }
                        None => {
                            // Empty. In blocking mode, signal the scheduler to deschedule this
                            // caller until a SYS_SEND wakes it; else non-blocking fail-value.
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

/// `#UD` dispatch (ALET-P1-011). A ring-3 task executed an instruction that does not exist. There
/// is no capability under which that is a request, so it goes straight to the supervisor — the same
/// policy an undeclared `#PF` gets, reached through a different entry path, which is the point.
#[no_mangle]
pub extern "sysv64" fn x86_undefined_opcode(rip: u64) {
    use kernel_core::faultclass::{classify, kind_name, verdict, Fault};
    // An illegal opcode is not a paging event: nothing was present/absent and nothing was written.
    // It is a USER fault by construction — `isr_ud_entry` runs `save_frame`, which sends any ring-0
    // arrival to `from_ring0_fatal` before this function is reached.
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
    supervise_ring3_fault(kind, verdict(kind), |id, reason| {
        kprintln!(
            "[usermode] ring-3 #UD at rip {:#x} -> {} : task {} TERMINATED ({:?}); system continues",
            rip,
            kind_name(kind),
            id,
            reason
        );
    });
}

/// Every other ring-3 exception (ADR-202): the task's own instruction raised `vector`, so the
/// task is terminated by the policy `#UD` gets.
#[no_mangle]
pub extern "sysv64" fn x86_ring3_exception(vector: u64) {
    use kernel_core::faultclass::{classify, kind_name, verdict, Fault};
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
    supervise_ring3_fault(kind, verdict(kind), |id, reason| {
        kprintln!(
            "[usermode] ring-3 exception vector {} -> {} : task {} TERMINATED ({:?}); system continues",
            vector,
            kind_name(kind),
            id,
            reason
        );
    });
}

/// Point every exception a ring-3 task can raise at its containment entry, for exactly as long as
/// `f` runs, then hand them back to the fatal handlers (ADR-202). Interrupts are off throughout.
fn with_ring3_traps<R>(f: impl FnOnce() -> R) -> R {
    // SAFETY: each address is a raw entry above that saves or checks the frame and unwinds to the
    // scheduler; installed and restored single-core with IF=0.
    unsafe {
        idt::install_ring3_fault_traps(
            addr_of!(isr_ud_entry) as u64,
            addr_of!(isr_gp_entry) as u64,
        );
        idt::install_ring3_extra_traps(&idt::Ring3Traps {
            de: addr_of!(isr_de_entry) as u64,
            db: addr_of!(isr_db_entry) as u64,
            nm: addr_of!(isr_nm_entry) as u64,
            ts: addr_of!(isr_ts_entry) as u64,
            np: addr_of!(isr_np_entry) as u64,
            ss: addr_of!(isr_ss_entry) as u64,
            mf: addr_of!(isr_mf_entry) as u64,
            ac: addr_of!(isr_ac_entry) as u64,
            xm: addr_of!(isr_xm_entry) as u64,
        });
    }
    let r = f();
    idt::restore_fatal_traps();
    r
}

/// [`run_program`] with the ring-3 exception entries installed; what the boot suite calls, since
/// the suite already runs with interrupts off.
fn run_program_contained(
    program: &kernel_core::elf::Placement,
    args: &[u8],
    services: &mut dyn kernel_core::progout::ProgramServices,
    budget: u32,
) -> Option<kernel_core::shell::ProgramRun> {
    with_ring3_traps(|| run_program(program, args, services, budget))
}

/// `#GP` dispatch (ALET-P1-011). A ring-3 task executed a privileged instruction. Same policy, third
/// entry path. The error code is reported because a #GP with a non-zero selector index means
/// something different from #GP(0) — and a handler that discards it cannot tell them apart.
#[no_mangle]
pub extern "sysv64" fn x86_general_protection(error_code: u64) {
    use kernel_core::faultclass::{classify, kind_name, verdict, Fault};
    let f = Fault {
        present: true,
        write: false,
        user: true,
        exec: false,
        reserved_bit: false,
        from_kernel: false,
        unrecognized: None,
    };
    let kind = classify(&f);
    supervise_ring3_fault(kind, verdict(kind), |id, reason| {
        kprintln!(
            "[usermode] ring-3 #GP (error {:#x}) -> {} : task {} TERMINATED ({:?}); system continues",
            error_code,
            kind_name(kind),
            id,
            reason
        );
    });
}

/// The one place a ring-3 fault becomes a supervisor decision, shared by `#PF`, `#UD` and `#GP`.
///
/// Factored out deliberately: three entry paths that each carried their own copy of this policy is
/// three places for the policy to diverge, and a divergence would show up as one vector containing
/// a fault that another escalates — the kind of inconsistency the register exists to prevent.
fn supervise_ring3_fault(
    kind: kernel_core::faultclass::FaultKind,
    verdict: kernel_core::faultclass::FaultVerdict,
    report: impl FnOnce(u64, kernel_core::supervisor::TerminationReason),
) {
    use kernel_core::faultclass::kind_name;
    use kernel_core::sched::TaskId;
    use kernel_core::supervisor::SupervisorAction;
    // SAFETY: single-threaded, IF=0 for the whole user-mode suite; only this path mutates it.
    let (action, id) = unsafe {
        let id = TaskId(*addr_of!(CURRENT_TASK));
        (
            (*addr_of_mut!(SUPERVISOR)).on_fault(Some(id), kind, verdict),
            id,
        )
    };
    match action {
        SupervisorAction::TaskTerminated(reason) => report(id.0, reason),
        SupervisorAction::Escalate(k) => {
            kprintln!("[usermode] ring-3 fault ESCALATED ({})", kind_name(k));
            usermode_fatal(104);
        }
    }
}

/// Timer IRQ dispatch. Acknowledge the PIC and mark the running task preempted so the scheduler
/// round-robins to the next one. The PIT runs free (periodic mode 3), so no re-arm is needed.
#[no_mangle]
pub extern "sysv64" fn x86_irq() {
    crate::pic::eoi(idt::TIMER_VECTOR);
    // SAFETY: single-threaded; only the running task's IRQ writes this, read by the scheduler.
    unsafe { (*addr_of_mut!(SCHED)).preempted = true };
}

/// `#PF` dispatch. An armed isolation trial treats a fault at the expected VA as the proof and
/// resumes (the task is abandoned); any UNEXPECTED fault stays fatal so bugs cannot hide here.
#[no_mangle]
pub extern "sysv64" fn x86_page_fault(fault_va: u64) {
    match current() {
        Some(t) if t.armed && fault_va == t.expect_fault_va => {
            t.isolation_held = true;
            t.fault_va = fault_va;
            t.armed = false;
        }
        _ => {
            // An UNEXPECTED fault from ring 3. This used to end the boot; now it goes to the supervisor
            // (REQ-REL-002, ADR-042). `isr_pf_entry` reaches here only from ring 3 (a ring-0 trap takes
            // `from_ring0_fatal`), so the fault is a user fault by construction — and the classifier says
            // what KIND, which is what the log needs and what the policy consumes. Returning from here
            // jumps to `resume_return`: the task is abandoned and the scheduler continues. That is the
            // kill-and-continue path, and the suite proves it by taking one on purpose.
            use kernel_core::faultclass::{classify, kind_name, verdict, Fault};
            use kernel_core::sched::TaskId;
            use kernel_core::supervisor::SupervisorAction;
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
            // SAFETY: single-threaded, IF=0; only this dispatcher mutates the supervisor.
            let (action, id) = unsafe {
                let id = TaskId(*addr_of!(CURRENT_TASK));
                (
                    (*addr_of_mut!(SUPERVISOR)).on_fault(Some(id), kind, verdict(kind)),
                    id,
                )
            };
            match action {
                SupervisorAction::TaskTerminated(reason) => {
                    kprintln!(
                        "[usermode] ring-3 #PF at {:#x} -> {} : task {} TERMINATED ({:?}); system continues",
                        fault_va,
                        kind_name(kind),
                        id.0,
                        reason
                    );
                    if let Some(t) = current() {
                        t.fault_va = fault_va;
                    }
                }
                SupervisorAction::Escalate(k) => {
                    kprintln!(
                        "[usermode] ring-3 #PF at {:#x} ESCALATED ({})",
                        fault_va,
                        kind_name(k)
                    );
                    usermode_fatal(104);
                }
            }
        }
    }
}

/// Fatal user-mode error — reached from the ring-0 guard and unexpected faults. Never returns.
#[no_mangle]
pub extern "sysv64" fn usermode_fatal(code: u32) -> ! {
    crate::exit::exit(code as i32)
}

/// Record what the running task reported this slice.
fn sched_report(magic: u64, exited: bool) {
    // SAFETY: single-threaded; only the running task's trap writes this, read by the scheduler.
    unsafe {
        let s = &mut *addr_of_mut!(SCHED);
        s.last_magic = magic;
        s.exited = exited;
    }
}

// ---------------------------------------------------------------------------
// Helpers.
// ---------------------------------------------------------------------------

/// A `&[u8]` view of an assembler-emitted stub between its `_start`/`_end` extern labels. Taking
/// the address of an `extern static` is `unsafe`, so the whole range read lives in one `unsafe`.
macro_rules! stub_bytes {
    ($start:ident, $end:ident) => {{
        // SAFETY: `$start`/`$end` bound a contiguous byte range in the kernel `.text`.
        unsafe {
            let s = addr_of!($start);
            let e = addr_of!($end);
            core::slice::from_raw_parts(s, (e as usize) - (s as usize))
        }
    }};
}

fn install_entries() {
    // SAFETY: valid raw interrupt entry points; called single-core with IF=0.
    unsafe {
        idt::install_usermode(
            addr_of!(isr_syscall_entry) as u64,
            addr_of!(isr_timer_entry) as u64,
            addr_of!(isr_pf_entry) as u64,
        );
    }
}

fn set_trial(t: Trial) {
    // SAFETY: single-threaded; install the trial the dispatcher reads for this excursion.
    unsafe { *addr_of_mut!(CURRENT) = Some(t) };
}
fn take_trial() -> Trial {
    // SAFETY: excursion complete; no other access to CURRENT exists.
    unsafe { (*addr_of_mut!(CURRENT)).take() }.expect("trial present")
}

/// Reclaim a mapped leaf page in `root`. (The page-table trees themselves are an intentional,
/// bounded, one-time boot-test leak — the pool has tens of thousands of frames; this runs once.)
fn free_leaf(root: u64, va: u64, f: Option<frames::Frame>) {
    if let Some(f) = f {
        vm::unmap_user(root, va);
        frames::free_as(f, Owner::USER);
    }
}

// ---------------------------------------------------------------------------
// Excursions.
// ---------------------------------------------------------------------------

/// Run one ring-3 syscall excursion in a fresh address space. `grant` decides whether the process
/// holds the `event.emit` capability. Returns `(authorized, event_count_after)`.
fn run_syscall(grant: bool) -> (bool, usize) {
    let root_main = vm::active_root();
    let root = match vm::build_space() {
        Some(r) => r,
        None => return (false, usize::MAX),
    };
    let code = vm::map_stub_frame(
        root,
        USER_CODE_VA,
        stub_bytes!(stub_syscall_start, stub_syscall_end),
    );
    let stack = vm::map_user(root, USER_STACK_VA, true);
    if code.is_none() || stack.is_none() {
        free_leaf(root, USER_STACK_VA, stack);
        free_leaf(root, USER_CODE_VA, code);
        return (false, usize::MAX);
    }

    let mut engine = CapEngine::new(0xA5A5, 1000);
    let mut caps = Vec::new();
    if grant {
        caps.push(engine.mint(
            "ring3-process",
            "event.emit",
            Scope::All,
            Constraints::none(),
        ));
    }
    set_trial(Trial {
        engine,
        store: Store::new(),
        caps,
        action: "event.emit",
        armed: false,
        expect_fault_va: 0,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });
    unsafe {
        *addr_of_mut!(PROCESS_INFO_RESULT) = u64::MAX;
    }

    let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    f.regs[RAX] = SYS_EMIT;
    f.regs[RDI] = 0;
    // SAFETY: `root` maps the running kernel; switch into it, run the ring-3 excursion until it
    // traps, restore the scheduler's space. The frame lives on this stack (kernel, shared slot 0).
    unsafe {
        vm::switch_to(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_to(root_main);
    }

    free_leaf(root, USER_STACK_VA, stack);
    free_leaf(root, USER_CODE_VA, code);
    let t = take_trial();
    (t.allowed, t.store.event_count())
}

/// Run one read-only process-info syscall and carry response through `SYS_EXIT`.
fn run_process_info(grant: bool) -> (u64, bool) {
    let root_main = vm::active_root();
    let root = match vm::build_space() {
        Some(root) => root,
        None => return (u64::MAX, false),
    };
    let code = vm::map_stub_frame(
        root,
        USER_CODE_VA,
        stub_bytes!(stub_process_info_exit_start, stub_process_info_exit_end),
    );
    let stack = vm::map_user(root, USER_STACK_VA, true);
    if code.is_none() || stack.is_none() {
        free_leaf(root, USER_STACK_VA, stack);
        free_leaf(root, USER_CODE_VA, code);
        return (u64::MAX, false);
    }

    let mut engine = CapEngine::new(0xA5A5, 1000);
    let mut caps = Vec::new();
    if grant {
        caps.push(engine.mint(
            "ring3-process",
            "process.inspect",
            Scope::All,
            Constraints::none(),
        ));
    }
    set_trial(Trial {
        engine,
        store: Store::new(),
        caps,
        action: "process.inspect",
        armed: false,
        expect_fault_va: 0,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });
    let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    f.regs[RAX] = SYS_PROCESS_INFO;
    f.regs[RDI] = 0;
    unsafe {
        vm::switch_to(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let result = unsafe { *addr_of!(PROCESS_INFO_RESULT) };
    let allowed = take_trial().allowed;
    free_leaf(root, USER_STACK_VA, stack);
    free_leaf(root, USER_CODE_VA, code);
    (result, allowed)
}

/// Prove hardware isolation: a ring-3 read of a supervisor-only page faults and is contained (not
/// fatal). Returns `(isolation_held, fault_va)`.
/// Run a ring-3 task that reads a supervisor-only page it never declared — an UNEXPECTED fault
/// (REQ-REL-002, ADR-042). Nothing is armed, so the supervisor's kill-and-continue path is what handles
/// it. Returns the task id the supervisor should have terminated.
fn run_unexpected_fault() -> u64 {
    let root_main = vm::active_root();
    let root = match vm::build_space() {
        Some(r) => r,
        None => return 0,
    };
    let code = vm::map_stub_frame(
        root,
        USER_CODE_VA,
        stub_bytes!(stub_read_start, stub_read_end),
    );
    let stack = vm::map_user(root, USER_STACK_VA, true);
    let sup = vm::map_supervisor(root, VA_SUP);
    if code.is_none() || stack.is_none() || sup.is_none() {
        free_leaf(root, VA_SUP, sup);
        free_leaf(root, USER_STACK_VA, stack);
        free_leaf(root, USER_CODE_VA, code);
        return 0;
    }

    // armed = false: the fault is NOT declared, so `x86_page_fault` must go to the supervisor.
    let t = run_in_space(
        root,
        root_main,
        VA_SUP,
        0,
        CapEngine::new(0xBEEF, 1000),
        Vec::new(),
        false,
        0,
    );
    let _ = t;
    // SAFETY: single-threaded; the id the excursion just used.
    let id = unsafe { *addr_of!(CURRENT_TASK) };

    free_leaf(root, VA_SUP, sup);
    free_leaf(root, USER_STACK_VA, stack);
    free_leaf(root, USER_CODE_VA, code);
    vm::destroy_space(root);
    id
}

/// ALET-P1-011: run one ring-3 task whose *only* instruction is an attack on an entry path, and
/// return the task id the supervisor terminated (0 = the excursion could not be set up).
///
/// `stub` is the adversarial code page. The task holds NO capabilities and asks for nothing — the
/// entire excursion exists to make the CPU take a specific vector from ring 3.
fn run_entry_attack(stub: &[u8]) -> u64 {
    let root_main = vm::active_root();
    let root = match vm::build_space() {
        Some(r) => r,
        None => return 0,
    };
    let code = vm::map_stub_frame(root, USER_CODE_VA, stub);
    let stack = vm::map_user(root, USER_STACK_VA, true);
    if code.is_none() || stack.is_none() {
        free_leaf(root, USER_STACK_VA, stack);
        free_leaf(root, USER_CODE_VA, code);
        return 0;
    }
    // armed = false: nothing about this fault is declared, so the dispatcher must reach the
    // supervisor rather than treat it as an expected isolation proof.
    let _ = run_in_space(
        root,
        root_main,
        0,
        0,
        CapEngine::new(0x11DE, 1000),
        Vec::new(),
        false,
        0,
    );
    // SAFETY: single-threaded; the id the excursion just used.
    let id = unsafe { *addr_of!(CURRENT_TASK) };
    free_leaf(root, USER_STACK_VA, stack);
    free_leaf(root, USER_CODE_VA, code);
    vm::destroy_space(root);
    id
}

/// ALET-P1-009 (`fuzz` half): prime all 15 registers with distinct sentinels, trap, let the kernel
/// compare the saved file, RESUME the same frame, and trap again.
///
/// The second resume is the half that matters. One check proves the SAVE direction; only a task
/// that comes back with the same registers proves the RESTORE direction, and a save/restore pair
/// that swaps two registers consistently would pass every offset const-assert and fail here.
///
/// Returns `(checks_run, first_mismatch_slot, frame_stayed_sane)`.
fn run_register_roundtrip() -> (u32, u32, bool) {
    // SAFETY: single-threaded; reset before the excursion that writes them.
    unsafe {
        *addr_of_mut!(REGFUZZ_CHECKS) = 0;
        *addr_of_mut!(REGFUZZ_MISMATCH) = 0;
        *addr_of_mut!(REGFUZZ_FRAME_SANE) = false;
    }

    let root_main = vm::active_root();
    let root = match vm::build_space() {
        Some(r) => r,
        None => return (0, 0, false),
    };
    let code = vm::map_stub_frame(
        root,
        USER_CODE_VA,
        stub_bytes!(stub_regfuzz_start, stub_regfuzz_end),
    );
    let stack = vm::map_user(root, USER_STACK_VA, true);
    if code.is_none() || stack.is_none() {
        free_leaf(root, USER_STACK_VA, stack);
        free_leaf(root, USER_CODE_VA, code);
        return (0, 0, false);
    }

    set_trial(Trial {
        engine: CapEngine::new(0x0F09, 1000),
        store: Store::new(),
        caps: Vec::new(),
        action: "regcheck",
        armed: false,
        expect_fault_va: 0,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });

    let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    for i in 0..15 {
        f.regs[i] = regfuzz_sentinel(i);
    }

    // SAFETY: single-threaded, IF=0. `root` identity-maps the running kernel exactly as
    // `run_in_space` requires, and the previous root is restored immediately after.
    unsafe {
        vm::switch_to(root);
        // TWO resumes of the SAME frame. `save_frame` writes back into this very struct (it is what
        // `CURRENT_FRAME` points at), so the second resume continues the task at the instruction
        // after its first `int 0x80`, carrying whatever the restore path put in its registers.
        resume_frame(&mut f as *mut TrapFrame);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let _ = take_trial();

    free_leaf(root, USER_STACK_VA, stack);
    free_leaf(root, USER_CODE_VA, code);
    vm::destroy_space(root);

    // SAFETY: excursion complete; single-threaded read-back.
    unsafe {
        (
            *addr_of!(REGFUZZ_CHECKS),
            *addr_of!(REGFUZZ_MISMATCH),
            *addr_of!(REGFUZZ_FRAME_SANE),
        )
    }
}

fn run_isolation() -> (bool, u64) {
    let root_main = vm::active_root();
    let root = match vm::build_space() {
        Some(r) => r,
        None => return (false, 0),
    };
    let code = vm::map_stub_frame(
        root,
        USER_CODE_VA,
        stub_bytes!(stub_read_start, stub_read_end),
    );
    let stack = vm::map_user(root, USER_STACK_VA, true);
    let sup = vm::map_supervisor(root, VA_SUP);
    if code.is_none() || stack.is_none() || sup.is_none() {
        free_leaf(root, VA_SUP, sup);
        free_leaf(root, USER_STACK_VA, stack);
        free_leaf(root, USER_CODE_VA, code);
        return (false, 0);
    }

    set_trial(Trial {
        engine: CapEngine::new(0xA5A5, 1000),
        store: Store::new(),
        caps: Vec::new(),
        action: "event.emit",
        armed: true,
        expect_fault_va: VA_SUP,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });

    let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    f.regs[RDI] = VA_SUP; // the supervisor page the ring-3 stub tries to read
                          // SAFETY: see `run_syscall`.
    unsafe {
        vm::switch_to(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_to(root_main);
    }

    free_leaf(root, VA_SUP, sup);
    free_leaf(root, USER_STACK_VA, stack);
    free_leaf(root, USER_CODE_VA, code);
    let t = take_trial();
    (t.isolation_held, t.fault_va)
}

/// Run one ring-3 process in a dedicated address space (`switch_to(root)` around the excursion,
/// restore `root_main` after). `armed`/`expect` mark whether a fault is the expected proof. Returns
/// the taken `Trial`.
#[allow(clippy::too_many_arguments)] // an isolated ring-3 excursion legitimately needs all of these
fn run_in_space(
    root: u64,
    root_main: u64,
    rdi: u64,
    rax: u64,
    engine: CapEngine,
    caps: Vec<CapToken>,
    armed: bool,
    expect: u64,
) -> Trial {
    set_trial(Trial {
        engine,
        store: Store::new(),
        caps,
        action: "event.emit",
        armed,
        expect_fault_va: expect,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });
    // A distinct id per excursion, so the supervisor's records name the task that actually faulted.
    // SAFETY: single-threaded; IF=0 for the suite.
    unsafe { *addr_of_mut!(CURRENT_TASK) += 1 };
    let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    f.regs[RAX] = rax;
    f.regs[RDI] = rdi;
    // SAFETY: `root` maps the running kernel; restored to `root_main` immediately after.
    unsafe {
        vm::switch_to(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    take_trial()
}

/// Prove **per-process address-space isolation**: two ring-3 processes in separate PML4 spaces,
/// where a page private to A is unreachable from B — even at the *same* virtual address. Returns
/// `(a_reached_own_page, b_isolated, b_fault_va)`.
fn run_cross_process_isolation() -> (bool, bool, u64) {
    let root_main = vm::active_root();
    let (root_a, root_b) = match (vm::build_space(), vm::build_space()) {
        (Some(a), Some(b)) => (a, b),
        _ => return (false, false, 0),
    };
    let stub_rs = stub_bytes!(stub_read_syscall_start, stub_read_syscall_end);
    // A: stub + stack + the private data page VA_P.
    let a_code = vm::map_stub_frame(root_a, USER_CODE_VA, stub_rs);
    let a_stack = vm::map_user(root_a, USER_STACK_VA, true);
    let a_data = vm::map_user(root_a, VA_P, true);
    // B: stub + stack only — VA_P deliberately left unmapped.
    let b_code = vm::map_stub_frame(root_b, USER_CODE_VA, stub_rs);
    let b_stack = vm::map_user(root_b, USER_STACK_VA, true);
    if a_code.is_none()
        || a_stack.is_none()
        || a_data.is_none()
        || b_code.is_none()
        || b_stack.is_none()
    {
        free_leaf(root_a, VA_P, a_data);
        free_leaf(root_a, USER_STACK_VA, a_stack);
        free_leaf(root_a, USER_CODE_VA, a_code);
        free_leaf(root_b, USER_STACK_VA, b_stack);
        free_leaf(root_b, USER_CODE_VA, b_code);
        return (false, false, 0);
    }

    // A reads its own VA_P (mapped) then makes an authorized syscall -> allowed proves both.
    let mut a_engine = CapEngine::new(0xA5A5, 1000);
    let a_caps =
        alloc::vec![a_engine.mint("process-a", "event.emit", Scope::All, Constraints::none())];
    let a = run_in_space(
        root_a, root_main, VA_P, SYS_EMIT, a_engine, a_caps, false, 0,
    );
    // B reads the SAME VA_P (unmapped in its space) -> armed fault at VA_P, contained.
    let b = run_in_space(
        root_b,
        root_main,
        VA_P,
        SYS_EMIT,
        CapEngine::new(0xA5A5, 1000),
        Vec::new(),
        true,
        VA_P,
    );

    free_leaf(root_a, VA_P, a_data);
    free_leaf(root_a, USER_STACK_VA, a_stack);
    free_leaf(root_a, USER_CODE_VA, a_code);
    free_leaf(root_b, USER_STACK_VA, b_stack);
    free_leaf(root_b, USER_CODE_VA, b_code);
    (a.allowed, b.isolation_held, b.fault_va)
}

// ---------------------------------------------------------------------------
// Capability-secure kernel IPC (gap register Issue 2). Two ring-3 processes in SEPARATE PML4 spaces
// exchange a message through a kernel endpoint — authorized by the same `CapEngine`, kernel-mediated,
// never shared user memory. x86-64 twin of the aarch64 IPC suite.
// ---------------------------------------------------------------------------

/// Run one endpoint excursion in space `root`: a ring-3 process with (optionally) an `action`
/// capability issues syscall `rax` with arg `rdi` and traps once. Returns whether it was authorized.
/// Precondition: `root` already maps the syscall stub + stack at the user VAs.
fn run_endpoint_excursion(
    root: u64,
    root_main: u64,
    action: &'static str,
    grant: bool,
    rax: u64,
    rdi: u64,
) -> bool {
    let mut engine = CapEngine::new(0xA5A5, 1000);
    let mut caps = Vec::new();
    if grant {
        caps.push(engine.mint("ipc-process", action, Scope::All, Constraints::none()));
    }
    set_trial(Trial {
        engine,
        store: Store::new(),
        caps,
        action,
        armed: false,
        expect_fault_va: 0,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });
    // A distinct id per excursion, so the supervisor's records name the task that actually faulted.
    // SAFETY: single-threaded; IF=0 for the suite.
    unsafe { *addr_of_mut!(CURRENT_TASK) += 1 };
    let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    f.regs[RAX] = rax;
    f.regs[RDI] = rdi;
    // SAFETY: `root` maps the running kernel; switch in, run the ring-3 excursion, restore.
    unsafe {
        vm::switch_to(root);
        resume_frame(&mut f as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    take_trial().allowed
}

/// IPC across address spaces, TIMED (ADR-179): `n` round trips between two ring-3 processes in
/// separate PML4 spaces through the kernel endpoint. One round trip is A sends, B receives, B sends
/// the reply, A receives: four ring-3 entries, four `int 0x80` traps, eight CR3 writes. That is MORE
/// crossing than a Linux pipe ping-pong (four syscalls, two context switches), so the comparison
/// errs against this kernel. One Trial serves every excursion, and SEND/RECV authorize on the
/// `evaluate` Allow arm, which builds nothing: the heap must not move across the timed loop.
///
/// Returns `(every_body_crossed_intact, nanoseconds_per_round_trip, heap_bytes_grown)`.
pub fn run_ipc_pingpong(n: u64) -> (bool, u64, isize) {
    use crate::hal::{ActiveHal, Hal};
    let root_main = vm::active_root();
    let (root_a, root_b) = match (vm::build_space(), vm::build_space()) {
        (Some(a), Some(b)) => (a, b),
        _ => return (false, 0, 0),
    };
    let stub = stub_bytes!(stub_syscall_start, stub_syscall_end);
    let a_code = vm::map_stub_frame(root_a, USER_CODE_VA, stub);
    let a_stack = vm::map_user(root_a, USER_STACK_VA, true);
    let b_code = vm::map_stub_frame(root_b, USER_CODE_VA, stub);
    let b_stack = vm::map_user(root_b, USER_STACK_VA, true);
    let mapped = a_code.is_some() && a_stack.is_some() && b_code.is_some() && b_stack.is_some();
    let mut ok = mapped;
    let mut ns = 0u64;
    let mut grown = 0isize;
    if mapped {
        let mut engine = CapEngine::new(0x1BC0, 1000);
        let caps =
            alloc::vec![engine.mint("ipc-bench", "ipc.msg", Scope::All, Constraints::none())];
        set_trial(Trial {
            engine,
            store: Store::new(),
            caps,
            action: "ipc.msg",
            armed: false,
            expect_fault_va: 0,
            allowed: false,
            isolation_held: false,
            fault_va: 0,
        });
        // SAFETY: single-threaded suite, IF=0; the endpoint starts empty.
        unsafe {
            *addr_of_mut!(ENDPOINT) = None;
            *addr_of_mut!(IPC_BLOCK_MODE) = false;
        }
        let trip = |root: u64, rax: u64, rdi: u64| {
            let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
            f.regs[RAX] = rax;
            f.regs[RDI] = rdi;
            // SAFETY: `root` maps the running kernel; switch in, one ring-3 syscall, switch back.
            unsafe {
                vm::switch_to(root);
                resume_frame(&mut f as *mut TrapFrame);
                vm::switch_to(root_main);
            }
        };
        let round = |i: u64| -> bool {
            trip(root_a, SYS_SEND, i);
            trip(root_b, SYS_RECV, 0);
            let got = unsafe { *addr_of!(IPC_RECEIVED) };
            trip(root_b, SYS_SEND, got ^ 0xA5A5_A5A5);
            trip(root_a, SYS_RECV, 0);
            got == i && unsafe { *addr_of!(IPC_RECEIVED) } == i ^ 0xA5A5_A5A5
        };
        ok &= round(0); // warm-up: first touches of both spaces happen outside the meter
        let heap0 = crate::heap::used_bytes();
        let t0 = ActiveHal::timer_ticks();
        for i in 1..=n {
            ok &= round(i);
        }
        let ticks = ActiveHal::timer_ticks().wrapping_sub(t0);
        grown = crate::heap::used_bytes() as isize - heap0 as isize;
        let hz = ActiveHal::timer_freq_hz().max(1);
        ns = ((ticks as u128 * 1_000_000_000) / (hz as u128 * n.max(1) as u128)) as u64;
        let _ = take_trial();
    }
    free_leaf(root_a, USER_STACK_VA, a_stack);
    free_leaf(root_a, USER_CODE_VA, a_code);
    free_leaf(root_b, USER_STACK_VA, b_stack);
    free_leaf(root_b, USER_CODE_VA, b_code);
    (ok, ns, grown)
}

/// Prove **capability-secure kernel IPC**: a message sent by one ring-3 process is delivered to
/// another in a DIFFERENT address space, through the kernel endpoint, only when both hold the
/// authorizing capability. Returns `(delivered_across_spaces, uncapable_send_denied,
/// uncapable_recv_denied)`.
fn run_ipc() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let (root_a, root_b) = match (vm::build_space(), vm::build_space()) {
        (Some(a), Some(b)) => (a, b),
        _ => return (false, false, false),
    };
    let stub = stub_bytes!(stub_syscall_start, stub_syscall_end);
    let a_code = vm::map_stub_frame(root_a, USER_CODE_VA, stub);
    let a_stack = vm::map_user(root_a, USER_STACK_VA, true);
    let b_code = vm::map_stub_frame(root_b, USER_CODE_VA, stub);
    let b_stack = vm::map_user(root_b, USER_STACK_VA, true);
    if a_code.is_none() || a_stack.is_none() || b_code.is_none() || b_stack.is_none() {
        free_leaf(root_a, USER_STACK_VA, a_stack);
        free_leaf(root_a, USER_CODE_VA, a_code);
        free_leaf(root_b, USER_STACK_VA, b_stack);
        free_leaf(root_b, USER_CODE_VA, b_code);
        return (false, false, false);
    }

    let body: u64 = 0xC0FF_EE42;

    // 1 — capable sender deposits, capable receiver drains; body survives the kernel trip.
    // SAFETY: single-threaded reset of the endpoint before the exchange.
    unsafe {
        *addr_of_mut!(ENDPOINT) = None;
        *addr_of_mut!(IPC_RECEIVED) = 0;
    }
    let send_ok = run_endpoint_excursion(root_a, root_main, "ipc.send", true, SYS_SEND, body);
    let recv_ok = run_endpoint_excursion(root_b, root_main, "ipc.recv", true, SYS_RECV, 0);
    let received = unsafe { *addr_of!(IPC_RECEIVED) };
    let spaces_distinct = root_a != root_b && root_a != root_main && root_b != root_main;
    let delivered = send_ok && recv_ok && received == body && spaces_distinct;

    // 2 — no ipc.send cap => cannot post (fail-closed, slot untouched).
    // SAFETY: single-threaded reset.
    unsafe { *addr_of_mut!(ENDPOINT) = None };
    let bad_send = run_endpoint_excursion(root_a, root_main, "ipc.send", false, SYS_SEND, body);
    let send_denied = !bad_send && unsafe { (*addr_of!(ENDPOINT)).is_none() };

    // 3 — no ipc.recv cap => cannot drain a queued message (fail-closed, slot intact).
    // SAFETY: single-threaded seed of a queued message.
    unsafe { *addr_of_mut!(ENDPOINT) = Some(body) };
    let bad_recv = run_endpoint_excursion(root_b, root_main, "ipc.recv", false, SYS_RECV, 0);
    let recv_denied = !bad_recv && unsafe { (*addr_of!(ENDPOINT)).is_some() };

    free_leaf(root_a, USER_STACK_VA, a_stack);
    free_leaf(root_a, USER_CODE_VA, a_code);
    free_leaf(root_b, USER_STACK_VA, b_stack);
    free_leaf(root_b, USER_CODE_VA, b_code);
    (delivered, send_denied, recv_denied)
}

/// Free each scheduled task's mapped leaf pages in its own space. (Table trees leak by design.)
fn cleanup_tasks(
    roots: &[u64; NTASK],
    code: &mut [Option<frames::Frame>; NTASK],
    stack: &mut [Option<frames::Frame>; NTASK],
) {
    for i in 0..NTASK {
        free_leaf(roots[i], USER_STACK_VA, stack[i].take());
        free_leaf(roots[i], USER_CODE_VA, code[i].take());
        // The page tables go back too: the console's `tasks` runs this again and again (ADR-199).
        if roots[i] != 0 {
            vm::destroy_space(roots[i]);
        }
    }
}

/// Set up NTASK tasks, each in its own space, all sharing USER_CODE_VA (a different space is the
/// only thing routing that VA to the right task's stub). Returns roots, or `None` on exhaustion.
fn setup_tasks(
    code: &mut [Option<frames::Frame>; NTASK],
    stack: &mut [Option<frames::Frame>; NTASK],
    stub_bytes: &[u8],
) -> Option<[u64; NTASK]> {
    let mut roots = [0u64; NTASK];
    for i in 0..NTASK {
        roots[i] = vm::build_space()?;
        code[i] = vm::map_stub_frame(roots[i], USER_CODE_VA, stub_bytes);
        stack[i] = vm::map_user(roots[i], USER_STACK_VA, true);
        if code[i].is_none() || stack[i].is_none() {
            cleanup_tasks(&roots, code, stack);
            return None;
        }
    }
    Some(roots)
}

/// Run the round-robin scheduler over two cooperative ring-3 tasks, EACH IN ITS OWN SPACE. Returns
/// `(round_robin_and_both_exited, every_slice_presented_its_own_magic, spaces_distinct)`.
fn run_scheduler() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let magics: [u64; NTASK] = [0xA1A1, 0xB2B2];
    let mut code: [Option<frames::Frame>; NTASK] = [None, None];
    let mut stack: [Option<frames::Frame>; NTASK] = [None, None];
    let roots = match setup_tasks(
        &mut code,
        &mut stack,
        stub_bytes!(stub_coop_start, stub_coop_end),
    ) {
        Some(r) => r,
        None => return (false, false, false),
    };
    // SAFETY: single-threaded; init the TCBs before any resume. Each frame is primed with its
    // task's magic in rbx (frame-primed, never written by the stub).
    unsafe {
        let tcbs = &mut *addr_of_mut!(TCBS);
        for i in 0..NTASK {
            let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
            f.regs[RBX] = magics[i];
            tcbs[i] = Tcb {
                frame: f,
                done: false,
            };
        }
    }

    // Scheduling POLICY driven by the shared kernel_core::sched::RoundRobin (REQ-KERN-005): the
    // x86-64 target drives the SAME scheduler proved on the host and used by the aarch64 + RISC-V
    // backends, performing only the context-switch MECHANISM (resume_frame + CR3 switch) behind the
    // TaskContext seam. `schedule_next` picks; a yielded task rotates to the tail; an exited task is
    // `finish`ed. Reproduces the same A,B,A,B,A,B,A,B order (asserted below).
    let mut policy = RoundRobin::new();
    for i in 0..NTASK {
        policy.spawn(TaskId(i as u64));
    }
    let mut order: Vec<(usize, u64)> = Vec::new();
    while let Some(TaskId(id)) = policy.schedule_next() {
        let slot = id as usize;
        sched_report(0, false); // reset for this slice
                                // SAFETY: roots[slot] maps the kernel; switch into the task's space, resume until it
                                // yields/exits, restore the scheduler's space. The TCB frame is kernel data (shared).
        unsafe {
            vm::switch_to(roots[slot]);
            resume_frame(&mut (*addr_of_mut!(TCBS))[slot].frame as *mut TrapFrame);
            vm::switch_to(root_main);
        }
        let (mag, exited) = unsafe {
            let s = &*addr_of!(SCHED);
            (s.last_magic, s.exited)
        };
        order.push((slot, mag));
        if exited {
            // SAFETY: single-threaded write of run state.
            unsafe { (*addr_of_mut!(TCBS))[slot].done = true };
            policy.finish(TaskId(id));
        }
        if order.len() > 4 * NTASK {
            break; // safety bound — a correct run is exactly 2*NTASK*2 (8) slices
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
    // Every slice must report the magic of the task that ran it — proof the full register file
    // (rbx magic) rode through each context switch. And because both tasks share ONE code VA in
    // DIFFERENT spaces, a correct magic each slice ALSO proves the per-slice CR3 switch happened.
    let magic_ok = order.len() == 8 && order.iter().all(|(slot, mag)| *mag == magics[*slot]);
    let spaces_distinct = roots[0] != roots[1] && roots[0] != root_main && roots[1] != root_main;
    (order_ok && both_done, magic_ok, spaces_distinct)
}

/// The console's `tasks` (ADR-199): the same advised run the boot suite proves, started at the
/// operator's word, so the resident advisor is consulted during the machine's life and not only
/// during its boot.
///
/// Interrupts are off for the whole run, as they are during the boot suite: the tasks' frames
/// already clear IF, and this closes the kernel-side window where a task's CR3 is loaded and the
/// desktop's pump could otherwise run from IRQ0.
pub fn run_tasks_live() -> kernel_core::shell::TaskRun {
    let (all_exited, own_magic, advised) =
        x86_64::instructions::interrupts::without_interrupts(run_advised_scheduler);
    kernel_core::shell::TaskRun {
        tasks: NTASK,
        all_exited,
        own_magic,
        advised,
    }
}

/// The window a program's `SYS_WRITE_CONSOLE` range is checked against is exactly its code page and
/// its stack page, contiguous: the check is sufficient only because the window IS the mapping.
const PROGRAM_WINDOW: () =
    assert!(USER_STACK_VA == USER_CODE_VA + 0x1000 && USER_STACK_TOP == USER_CODE_VA + 0x2000);
/// A console-started program's own layout (ADR-211), independent of the boot suites' stubs: up to
/// [`PROGRAM_CODE_PAGES`] pages of code, then one stack page, then up to [`PROGRAM_DATA_PAGES`] writable data pages, all
/// contiguous so one range check still covers a program's whole address space.
pub const PROGRAM_CODE_PAGES: u64 = 16;
const PROGRAM_STACK_VA: u64 = USER_CODE_VA + PROGRAM_CODE_PAGES * 0x1000;
const PROGRAM_STACK_TOP: u64 = PROGRAM_STACK_VA + 0x1000;
const PROGRAM_DATA_VA: u64 = PROGRAM_STACK_TOP;
/// Pages of writable data a program may declare above its stack (ADR-214).
pub const PROGRAM_DATA_PAGES: u64 = 16;

/// The running program's `console.output` grant (ADR-204); `None` whenever no `run` is in progress.
static mut PROGRAM_GRANT: Option<kernel_core::progout::Grant> = None;
/// The running program's pages (ADR-210): its data page exists only if it declared one.
static mut PROGRAM_WINDOW_NOW: kernel_core::progout::Window = kernel_core::progout::Window {
    code_va: USER_CODE_VA,
    stack_va: PROGRAM_STACK_VA,
    stack_top: PROGRAM_STACK_TOP,
    data_top: PROGRAM_STACK_TOP,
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
pub const USERLAND_HELLO: &[u8] = include_bytes!("../../userland/bin/x86_64/hello.elf");
/// `show`, from `userland/` (ADR-207): seeded, prints an object from the namespace.
pub const USERLAND_SHOW: &[u8] = include_bytes!("../../userland/bin/x86_64/show.elf");
/// `sort`, from `userland/` (ADR-286): rewrites the object its operator names.
pub const USERLAND_SORT: &[u8] = include_bytes!("../../userland/bin/x86_64/sort.elf");
/// `edit`, from `userland/` (ADR-320): a text editor in its own window.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_EDIT: &[u8] = include_bytes!("../../userland/bin/x86_64/edit.elf");
/// `dial` (ADR-301): one TCP conversation with the address its operator typed.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_DIAL: &[u8] = include_bytes!("../../userland/bin/x86_64/dial.elf");
/// The seeded server (ADR-309).
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_ECHOD: &[u8] = include_bytes!("../../userland/bin/x86_64/echod.elf");
/// `query`, from `userland/` (ADR-327): seeded, one datagram out and the answer in.
#[cfg_attr(not(feature = "interactive"), allow(dead_code))]
pub const USERLAND_QUERY: &[u8] = include_bytes!("../../userland/bin/x86_64/query.elf");
/// `tally` (ADR-292): counts the objects of the namespace and their bytes.
pub const USERLAND_TALLY: &[u8] = include_bytes!("../../userland/bin/x86_64/tally.elf");
/// `probe`, from `userland/` (ADR-207): the boot suite's probe of `SYS_FS_READ`; never seeded.
const USERLAND_PROBE: &[u8] = include_bytes!("../../userland/bin/x86_64/probe.elf");
/// `counter`, from `userland/` (ADR-210): seeded, a program with real mutable globals.
pub const USERLAND_COUNTER: &[u8] = include_bytes!("../../userland/bin/x86_64/counter.elf");
/// `big`, from `userland/` (ADR-211): three pages of code, so it runs only if the machine maps
/// every page the segment declares. Not seeded; the boot suite's.
const USERLAND_BIG: &[u8] = include_bytes!("../../userland/bin/x86_64/big.elf");
/// `wide`, from `userland/` (ADR-214): three pages of `.bss`, so it runs only if the machine maps,
/// zeroes and serves reads into every data page it declares. Not seeded; the boot suite's.
const USERLAND_WIDE: &[u8] = include_bytes!("../../userland/bin/x86_64/wide.elf");
/// `draw`, from `userland/` (ADR-215): seeded, a program with its own desktop window.
pub const USERLAND_DRAW: &[u8] = include_bytes!("../../userland/bin/x86_64/draw.elf");
/// `snake`, from `userland/` (ADR-222): seeded, a game in its own colour window.
pub const USERLAND_SNAKE: &[u8] = include_bytes!("../../userland/bin/x86_64/snake.elf");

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

/// Where this target places a program: ring-3 code at [`USER_CODE_VA`] (ADR-201).
pub const PROGRAM_TARGET: kernel_core::elf::Target = kernel_core::elf::Target {
    machine: kernel_core::elf::Machine::X86_64,
    code_va: USER_CODE_VA,
    code_pages: PROGRAM_CODE_PAGES,
    data_va: PROGRAM_DATA_VA,
    data_pages: PROGRAM_DATA_PAGES,
};

/// The console's `run NAME` and `together` (ADR-201, ADR-212): each program one ring-3 task in its
/// own address space, admitted through the resident advisor and dispatched by the priority
/// scheduler, with interrupts off as in [`run_tasks_live`]. Every frame they take is given back.
pub fn run_programs_live(
    set: &[(&kernel_core::elf::Placement, &[u8])],
    services: &mut dyn kernel_core::progout::ProgramServices,
) -> Option<Vec<kernel_core::shell::ProgramRun>> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        // IRQ0 ends a ring-3 slice only through the preemption entry; the desktop's plain handler
        // goes back the moment the run is over (ADR-203).
        // SAFETY: `isr_timer_entry` is the raw preemption entry the boot suite proves; IF=0.
        unsafe { idt::install_preemption_timer(addr_of!(isr_timer_entry) as u64) };
        let runs = crate::pic::with_timer_unmasked(|| {
            with_ring3_traps(|| run_programs(set, services, PROGRAM_SLICES))
        });
        idt::restore_timer();
        runs
    })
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
/// `PROGRAM_OUT`, `PROGRAM_WINDOW_NOW`), swapped in for each of its slices and back out after, so
/// the trap handler serves whichever program is running without knowing there are others.
struct Slot {
    /// Where its code pages start, so they can be unmapped.
    vaddr: u64,
    root: u64,
    code: Vec<frames::Frame>,
    stack: Option<frames::Frame>,
    /// Its writable pages, from [`PROGRAM_DATA_VA`] up (ADR-210, ADR-214).
    data: Vec<frames::Frame>,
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
    /// SAFETY: single-threaded, IF=0 in the kernel; nothing else touches these statics meanwhile.
    unsafe fn swap_onto_cpu(&mut self) {
        core::ptr::swap(&mut self.frame, &raw mut (*addr_of_mut!(TCBS))[0].frame);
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

/// Give back every page a program run mapped, and its address space.
fn free_program_pages(
    root: u64,
    vaddr: u64,
    code: &mut Vec<frames::Frame>,
    stack: &mut Option<frames::Frame>,
    data: &mut Vec<frames::Frame>,
) {
    for (i, f) in core::mem::take(data).into_iter().enumerate() {
        free_leaf(root, PROGRAM_DATA_VA + i as u64 * 0x1000, Some(f));
    }
    free_leaf(root, PROGRAM_STACK_VA, stack.take());
    for (i, f) in core::mem::take(code).into_iter().enumerate() {
        free_leaf(root, vaddr + i as u64 * 0x1000, Some(f));
    }
    vm::destroy_space(root);
}

/// Give a program its address space: code pages (ADR-211), stack page with its arguments at the
/// top (ADR-206), data page if declared (ADR-210), and an entry frame. `None` = it cannot be
/// placed; whatever was taken is given back.
fn place_program(program: &kernel_core::elf::Placement, args: &[u8]) -> Option<Slot> {
    if args.len() > kernel_core::elf::MAX_ARGS {
        return None;
    }
    let root = vm::build_space()?;
    let mut code: Vec<frames::Frame> = Vec::new();
    for (i, chunk) in program.code.chunks(0x1000).enumerate() {
        match vm::map_stub_frame(root, program.vaddr + i as u64 * 0x1000, chunk) {
            Some(f) => code.push(f),
            None => break,
        }
    }
    let code_ok = code.len() == program.code.len().div_ceil(0x1000).max(1);
    let mut stack = vm::map_user(root, PROGRAM_STACK_VA, true);
    // The writable pages the program declared (ADR-210, ADR-214), contiguous above the stack,
    // zero past the bytes the image carries, so `.bss` starts zeroed.
    let pages = (program.data_memsz as usize).div_ceil(0x1000);
    let mut data: Vec<frames::Frame> = Vec::with_capacity(pages);
    for i in 0..pages {
        let Some(f) = vm::map_user(root, PROGRAM_DATA_VA + i as u64 * 0x1000, true) else {
            break;
        };
        let bytes = program
            .data
            .get(i * 0x1000..)
            .map_or(&[][..], |rest| &rest[..rest.len().min(0x1000)]);
        // SAFETY: `f` is the zeroed page just mapped, identity-mapped and kernel-writable; `bytes`
        // is at most one page of the image's data.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), f.addr() as *mut u8, bytes.len()) };
        data.push(f);
    }
    let data_ok = data.len() == pages;
    let Some(st) = stack.filter(|_| code_ok && data_ok) else {
        free_program_pages(root, program.vaddr, &mut code, &mut stack, &mut data);
        return None;
    };
    // The arguments sit at the top of the stack page, 16-aligned, and the stack starts below them
    // (ADR-206); the program is entered with their address and length in rdi and rsi.
    let args_at = ((args.len() + 15) & !15) as u64;
    let args_va = PROGRAM_STACK_TOP - args_at;
    // SAFETY: `st` is the zeroed stack frame just allocated, identity-mapped and kernel-writable;
    // the copy stays inside its last `args_at` bytes.
    unsafe {
        core::ptr::copy_nonoverlapping(
            args.as_ptr(),
            (st.addr() + 0x1000 - args_at as usize) as *mut u8,
            args.len(),
        )
    };
    // Preemptible (ADR-203): IF is set in ring 3, so the PIT ends a slice the program never
    // yields; the kernel side stays IF=0. At a function's entry `rsp + 8` is 16-aligned, as if a
    // `call` had pushed a return address (ADR-207).
    let mut frame = TrapFrame::new_user(program.entry, args_va - 8, RFLAGS_IF);
    frame.regs[RDI] = args_va;
    frame.regs[RSI] = args.len() as u64;
    // A fresh supervisor id per program, so a fault is charged to THIS program and its record can
    // be reaped (ADR-202). SAFETY: single-threaded; the run owns this counter while it runs.
    let task = unsafe {
        *addr_of_mut!(CURRENT_TASK) += 1;
        *addr_of!(CURRENT_TASK)
    };
    let data_top = PROGRAM_DATA_VA + data.len() as u64 * 0x1000;
    Some(Slot {
        vaddr: program.vaddr,
        root,
        code,
        stack,
        data,
        frame,
        task,
        grant: Some(kernel_core::progout::Grant::new(task ^ 0xA11E_7A0A)),
        window: kernel_core::progout::Window {
            code_va: USER_CODE_VA,
            stack_va: PROGRAM_STACK_VA,
            stack_top: PROGRAM_STACK_TOP,
            data_top,
        },
        out: kernel_core::progout::OutputSink::new(),
        run: kernel_core::shell::ProgramRun::default(),
        nap: kernel_core::jobs::Nap::default(),
    })
}

/// Wait for the next interrupt for a sleeping program (ADR-287). Both callers of a blocking run keep
/// the PIT periodic and IRQ0 unmasked, so a tick ends the halt; it lands on the plain handler, which
/// leaves none latched to end the next program's slice at once. The caller has IF clear.
fn wait_for_sleeper() {
    idt::restore_timer();
    x86_64::instructions::interrupts::enable_and_hlt();
    x86_64::instructions::interrupts::disable();
    // SAFETY: `isr_timer_entry` is the raw preemption entry the boot suite proves; IF=0.
    unsafe { idt::install_preemption_timer(addr_of!(isr_timer_entry) as u64) };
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
    root_main: u64,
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
    // back after the turn and the next id handed out is never one a live program holds. As in
    // `run_advised_scheduler`: switch into the program's space, resume it until it yields or
    // exits, restore the console's space.
    let high = unsafe {
        (*addr_of_mut!(SCHED)).preempted = false;
        let high = *addr_of!(CURRENT_TASK);
        *addr_of_mut!(CURRENT_TASK) = slot.task;
        slot.swap_onto_cpu();
        vm::switch_to(slot.root);
        resume_frame(&mut (*addr_of_mut!(TCBS))[0].frame as *mut TrapFrame);
        vm::switch_to(root_main);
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
    // lands in its saved rax (ADR-207); the entry stub's own writeback happened first.
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(req) = unsafe { (*addr_of_mut!(PENDING_FS)).take() } {
        if let (Some(c), Some(st)) = (slot.code.first().copied(), slot.stack) {
            // SAFETY: `c`, `st` and the data frames are this program's own identity-mapped
            // frames, one page each and distinct, untouched while it is off the CPU.
            let mut views: [&mut [u8]; kernel_core::progout::DATA_CEILING_PAGES] =
                core::array::from_fn(|i| match slot.data.get(i) {
                    Some(d) => unsafe {
                        core::slice::from_raw_parts_mut(d.addr() as *mut u8, 0x1000)
                    },
                    None => &mut [],
                });
            // SAFETY: as above.
            slot.frame.regs[RAX] = unsafe {
                kernel_core::progout::serve_fs(
                    &req,
                    services,
                    core::slice::from_raw_parts(c.addr() as *const u8, 0x1000),
                    core::slice::from_raw_parts_mut(st.addr() as *mut u8, 0x1000),
                    &mut views[..slot.data.len()],
                )
            };
            // Nothing from the peer yet (ADR-301): it sleeps a little and asks again, on the
            // sleep budget, so a silent peer holds the console no longer than a sleeper.
            if kernel_core::progout::must_wait(&req, slot.frame.regs[RAX]) {
                slot.nap.sleep(now_ns(), kernel_core::progsock::POLL_NAP_NS);
            }
        }
    }
    // A frame the handler admitted is gathered from THIS program's data frames into its window,
    // and the verdict lands in its saved rax (ADR-215).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(req) = unsafe { (*addr_of_mut!(PENDING_PRESENT)).take() } {
        slot.frame.regs[RAX] = if present_frame(slot, &req) {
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
        slot.frame.regs[RAX] = event;
    }
    // A sleep is recorded on THIS program's slot; whoever gives the turns holds them back until the
    // clock passes it (ADR-287).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(ns) = unsafe { (*addr_of_mut!(PENDING_SLEEP)).take() } {
        slot.nap.sleep(now_ns(), ns);
        slot.frame.regs[RAX] = 0;
    }
    // Growth is mapped into THIS program's space, zeroed, above what it holds (ADR-230).
    // SAFETY: single-threaded; the program is off the CPU.
    if let Some(pages) = unsafe { (*addr_of_mut!(PENDING_BRK)).take() } {
        slot.frame.regs[RAX] = grow_data(slot, pages);
    }
    None
}

/// Map `pages` zeroed writable pages above a program's data and widen its window to them (ADR-230):
/// the new top, or `u64::MAX` with nothing kept when the frames run out.
fn grow_data(slot: &mut Slot, pages: usize) -> u64 {
    let held = slot.data.len();
    for i in held..held + pages {
        match vm::map_user(slot.root, PROGRAM_DATA_VA + i as u64 * 0x1000, true) {
            Some(f) => slot.data.push(f),
            None => {
                for (j, f) in slot.data.drain(held..).enumerate() {
                    free_leaf(
                        slot.root,
                        PROGRAM_DATA_VA + (held + j) as u64 * 0x1000,
                        Some(f),
                    );
                }
                return u64::MAX;
            }
        }
    }
    slot.window.data_top = PROGRAM_DATA_VA + slot.data.len() as u64 * 0x1000;
    slot.window.data_top
}

/// Show an admitted frame in the program's desktop window (ADR-215). `false` when there is no live
/// desktop, another program holds the window, or the operator closed it.
fn present_frame(slot: &Slot, req: &kernel_core::progout::PresentRequest) -> bool {
    // SAFETY: the data frames are this program's own identity-mapped frames, one page each,
    // untouched while it is off the CPU.
    let views: [&[u8]; kernel_core::progout::DATA_CEILING_PAGES] =
        core::array::from_fn(|i| match slot.data.get(i) {
            Some(d) => unsafe { core::slice::from_raw_parts(d.addr() as *const u8, 0x1000) },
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
        // No live desktop in a gate image: the frame is refused.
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
    use kernel_core::priosched::{Priority, PriorityScheduler};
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
    // SAFETY: single-threaded; no read is pending before any program has run.
    unsafe {
        *addr_of_mut!(PENDING_FS) = None;
        *addr_of_mut!(PENDING_PRESENT) = None;
        *addr_of_mut!(PENDING_POLL) = false;
        *addr_of_mut!(PENDING_BRK) = None;
        *addr_of_mut!(PENDING_SLEEP) = None;
    }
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
    Some(slots.into_iter().map(Slot::finish).collect())
}

/// Programs left running in the background (ADR-213). Touched only by the console's thread with
/// interrupts off.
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

    x86_64::instructions::interrupts::without_interrupts(|| {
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
        // SAFETY: single-threaded, IF=0; nothing else touches the table meanwhile.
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
    })
}

/// Whether any program is left running (ADR-213).
pub fn jobs_live() -> bool {
    // SAFETY: a read of the table on the console's own thread, which is the only one that writes it.
    unsafe { !(*addr_of!(JOBS)).is_empty() }
}

/// One turn for the next background program (ADR-213), from the console's idle loop. A program
/// that ended in it is taken out, its pages given back, and handed to `ended`.
///
/// Fenced exactly as [`run_programs_live`] fences a run: the preemption entry owns IRQ0 and the
/// ring-3 traps are armed for this one turn only, so between turns the desktop's plain timer
/// handler is back.
pub fn tick_jobs_live(
    services: &mut dyn kernel_core::progout::ProgramServices,
    ended: &mut dyn FnMut(u32, &kernel_core::jobs::JobName, &kernel_core::shell::ProgramRun),
) {
    // With every program asleep there is no turn to set the machine up for (ADR-287).
    if jobs_asleep() {
        reclaim_jobs(ended);
        return;
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        crate::pic::with_timer_unmasked(|| {
            // A tick latched while IRQ0 was masked at the console would fire the moment the slice
            // enters ring 3 and end it before one instruction ran - every turn, so a background
            // program would never move. Let it land on the plain handler first, then restart the
            // period so the slice gets a whole one.
            x86_64::instructions::interrupts::enable();
            core::hint::spin_loop();
            x86_64::instructions::interrupts::disable();
            crate::pit::init();
            // SAFETY: `isr_timer_entry` is the raw preemption entry the boot suite proves; IF=0.
            unsafe { idt::install_preemption_timer(addr_of!(isr_timer_entry) as u64) };
            with_ring3_traps(|| tick_jobs(services, ended))
        });
        idt::restore_timer();
        // The slice ended on the preemption entry, which never asks for the desktop to be pumped,
        // and turns follow each other faster than the plain handler can fire: ask for it here so a
        // program that never yields cannot freeze the screen. The console's input poll serves it.
        #[cfg(feature = "interactive")]
        crate::desktop::request_pump();
    })
}

/// [`tick_jobs_live`] without the fence: the caller owns IRQ0 and the ring-3 traps (the boot
/// suite, which holds both for its whole run).
fn tick_jobs(
    services: &mut dyn kernel_core::progout::ProgramServices,
    ended: &mut dyn FnMut(u32, &kernel_core::jobs::JobName, &kernel_core::shell::ProgramRun),
) {
    use kernel_core::mlsched::resident;
    use kernel_core::taskfeat::{JobId, UserId};

    let root_main = vm::active_root();
    // SAFETY: single-threaded, IF=0; the table is the console thread's own.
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
    let finished = done.and_then(|(id, outcome)| {
        resident::observe_outcome(JobId(2), UserId(0), outcome);
        jobs.take(id)
    });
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
    // SAFETY: single-threaded, IF=0 for the round; the table is the console thread's own.
    let gone = x86_64::instructions::interrupts::without_interrupts(|| {
        kernel_core::reclaim::resident::with(|r| unsafe {
            (*addr_of_mut!(JOBS)).reclaim(r, meter, Slot::pages)
        })
    });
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

    // SAFETY: single-threaded, IF=0 for the take; the table is the console thread's own.
    let job = x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        (*addr_of_mut!(JOBS)).take(id)
    })?;
    resident::observe_outcome(JobId(2), UserId(0), Outcome::Evicted);
    Some((job.name, job.slot.finish()))
}
/// Run two **real ring-3 tasks** — own address spaces, own trap frames, real `iretq` context
/// switches — admitted through the machine's **resident risk advisor** and dispatched by the shared
/// `PriorityScheduler` (REQ-ML-003, ADR-056).
///
/// The x86-64 counterpart of the aarch64 and RISC-V scenarios. It landed last, and deliberately so:
/// this target's ring-3 gate was red on the `trapframe` defect (the `SYS_REGCHECK` return value
/// overwriting the one register the second check needed in order to *be* a second check), and wiring
/// a model into a target whose user-mode gate cannot pass would have proved nothing about either.
///
/// The mechanism is untouched — the same `resume_frame` + CR3 switch [`run_scheduler`] exercises.
/// What differs: each task is described to the advisor at admission with the memory it actually
/// mapped, dispatch comes from `PriorityScheduler::schedule_next`, and both the dispatch and the exit
/// are fed back into what the NEXT advice reads.
///
/// Returns `(both_ran_and_exited, every_slice_presented_its_own_magic, both_were_advised)`.
fn run_advised_scheduler() -> (bool, bool, bool) {
    use crate::hal::{ActiveHal, Hal};
    use kernel_core::mlsched::resident;
    use kernel_core::priosched::{Priority, PriorityScheduler};
    use kernel_core::taskfeat::{JobId, Outcome, TaskSubmission, UserId};

    let root_main = vm::active_root();
    let magics: [u64; NTASK] = [0xC3C3, 0xD4D4];
    let mut code: [Option<frames::Frame>; NTASK] = [None, None];
    let mut stack: [Option<frames::Frame>; NTASK] = [None, None];
    let roots = match setup_tasks(
        &mut code,
        &mut stack,
        stub_bytes!(stub_coop_start, stub_coop_end),
    ) {
        Some(r) => r,
        None => return (false, false, false),
    };
    // SAFETY: single-threaded; init the TCBs before any resume.
    unsafe {
        let tcbs = &mut *addr_of_mut!(TCBS);
        for i in 0..NTASK {
            let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
            f.regs[RBX] = magics[i];
            tcbs[i] = Tcb {
                frame: f,
                done: false,
            };
        }
    }

    let advices_before = resident::stats().map(|s| s.advices).unwrap_or(0);

    // Admission: each task is described with what it ACTUALLY holds on this machine — one code page
    // and one stack page — rather than with a plausible-looking constant.
    let mut policy = PriorityScheduler::default();
    let now_secs = ActiveHal::ticks_to_ns(ActiveHal::timer_ticks()) / 1_000_000_000;
    for i in 0..NTASK {
        let submission = TaskSubmission {
            sched_class: 2,
            priority: 5,
            cpu_millis: 500,
            memory_pages: 2,
            // No per-task disk request this kernel can measure, and it says so rather than reporting
            // a zero it never observed.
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
        // SAFETY: identical to `run_scheduler` — switch into the task's space, resume until it
        // yields or exits, restore the scheduler's space.
        unsafe {
            vm::switch_to(roots[slot]);
            resume_frame(&mut (*addr_of_mut!(TCBS))[slot].frame as *mut TrapFrame);
            vm::switch_to(root_main);
        }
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
            resident::observe_outcome(JobId(1), UserId(0), Outcome::Finished);
        }
        if order.len() > 4 * NTASK {
            break;
        }
    }

    cleanup_tasks(&roots, &mut code, &mut stack);

    // The interleaving is deliberately NOT asserted: advice may reorder equals, and demanding a fixed
    // order would be asserting that the advisor had no effect. That every task gets every slice and
    // exits IS asserted — nothing invented, dropped or starved.
    let slices = [
        order.iter().filter(|(s, _)| *s == 0).count(),
        order.iter().filter(|(s, _)| *s == 1).count(),
    ];
    let both_done = unsafe {
        let t = &*addr_of!(TCBS);
        t[0].done && t[1].done
    };
    let ran_ok = both_done && order.len() == 8 && slices[0] == 4 && slices[1] == 4;
    let magic_ok = order.iter().all(|(slot, mag)| *mag == magics[*slot]);
    let both_advised = resident::stats()
        .map(|s| s.advices == advices_before + NTASK as u64)
        .unwrap_or(false);
    (ran_ok, magic_ok, both_advised)
}

/// Prove **timer-driven (involuntary) preemption**: two ring-3 tasks that never yield (tight
/// increment loops, IF set) are preempted by the PIT's IRQ0 and round-robined. Returns
/// `(both_tasks_preempted_fairly, each_task_progressed_across_preemptions)`.
fn run_preemptive() -> (bool, bool) {
    let root_main = vm::active_root();
    let mut code: [Option<frames::Frame>; NTASK] = [None, None];
    let mut stack: [Option<frames::Frame>; NTASK] = [None, None];
    let roots = match setup_tasks(
        &mut code,
        &mut stack,
        stub_bytes!(stub_spin_start, stub_spin_end),
    ) {
        Some(r) => r,
        None => return (false, false),
    };
    // Preemptible frames: IF set (RFLAGS 0x202), rbx = progress (0), rcx = bounded fallback.
    // SAFETY: single-threaded; init the TCBs before any resume.
    unsafe {
        let tcbs = &mut *addr_of_mut!(TCBS);
        for tcb in tcbs.iter_mut() {
            let mut f = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_IF);
            f.regs[RBX] = 0;
            f.regs[RCX] = SPIN_COUNTDOWN;
            *tcb = Tcb {
                frame: f,
                done: false,
            };
        }
    }

    const SLICES: usize = 6;
    // A task that got no CPU in its slices on a starved host is given more, up to this many in all.
    const MAX_SLICES: usize = 10 * SLICES;
    let mut counts = [0usize; NTASK];
    let mut last_progress = [0u64; NTASK];
    let mut seen = [false; NTASK];
    let mut progress_ok = true;
    let mut clean = true; // no task self-exited (i.e. the timer actually fired every slice)
    let mut cur = 0usize;
    for turn in 0..MAX_SLICES {
        if turn >= SLICES && last_progress.iter().all(|&p| p > 0) {
            break;
        }
        let slot = cur % NTASK;
        // SAFETY: single-threaded reset of the slice report.
        unsafe {
            let s = &mut *addr_of_mut!(SCHED);
            s.preempted = false;
            s.exited = false;
        }
        // The production desktop cadence is 1 kHz, but a 1 ms qualification slice can expire
        // while the TCG vCPU is descheduled between rearm and the first ring-3 instruction. Use a
        // 10 ms proof slice here; this changes only the selftest's timing, not the live scheduler.
        crate::pit::init_at_hz(100);
        // SAFETY: roots[slot] maps the kernel; run the task until the timer preempts it.
        unsafe {
            vm::switch_to(roots[slot]);
            resume_frame(&mut (*addr_of_mut!(TCBS))[slot].frame as *mut TrapFrame);
            vm::switch_to(root_main);
        }
        let (was_preempt, was_exit, progress) = unsafe {
            let s = &*addr_of!(SCHED);
            (
                s.preempted,
                s.exited,
                (*addr_of!(TCBS))[slot].frame.regs[RBX],
            )
        };
        if was_exit || !was_preempt {
            clean = false; // timer never fired (countdown drained) or an unexpected return
            break;
        }
        // What this invariant is FOR is state preservation: the counter a task built up in `rbx`
        // must still be there when the timer takes the CPU away and gives it back. Going BACKWARDS
        // is the failure — it means a resume handed the task a frame that was not its own.
        //
        // Requiring a STRICT advance every slice asserted something else as well: that the task got
        // enough CPU to execute at least one `inc` before IRQ0 arrived. That is a statement about
        // the HOST, not about Aletheia. `pit::rearm()` above already removed most of it by starting
        // the slice budget when the task starts rather than letting it inherit whatever was left of
        // a free-running 10 ms period — but a TCG vCPU thread can still be descheduled by the host
        // between `rearm` and the `iret` into ring 3, and the period then elapses in wall-clock with
        // the guest not running. Observed: this leg passed, failed, then passed twice on identical
        // code, with the difference being what else the workstation was doing.
        //
        // So the per-slice check is the one that cannot be flaky and cannot be vacuous — never
        // backwards — and the "it really did run" half is asserted ONCE at the end, over the whole
        // run, where a slice that got no CPU is absorbed by the slices that did.
        if seen[slot] && progress < last_progress[slot] {
            progress_ok = false; // state was LOST across the involuntary switch
        }
        seen[slot] = true;
        last_progress[slot] = progress;
        counts[slot] += 1;
        cur = (cur + 1) % NTASK;
    }

    // Restore the production 1 kHz cadence before the remaining boot/live path resumes.
    crate::pit::init();

    cleanup_tasks(&roots, &mut code, &mut stack);

    let fair = clean && counts.iter().all(|&c| c > 0);
    // The other half of the progress claim, asserted over the whole run rather than per slice: every
    // task must have got somewhere. A task whose counter is still 0 after every slice either never
    // ran or never kept anything, and both of those are the failure this invariant is named for.
    let advanced = last_progress.iter().all(|&p| p > 0);
    (fair, progress_ok && advanced && clean)
}

/// Real blocking IPC on x86-64 (REQ-IPC-010) — the aarch64/RISC-V twin: a receiver that `recv`s an
/// EMPTY endpoint BLOCKS (descheduled via `kernel_core::sched`), a sender's `send` WAKES it and the
/// kernel delivers the body across PML4 spaces (into the receiver's saved `rdi`), and the woken
/// receiver RESUMES past its `int 0x80` and exits reporting the body. Returns
/// `(recv_blocked, send_woke_and_delivered, receiver_resumed_with_body)`.
fn run_blocking_ipc() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let (root_r, root_s) = match (vm::build_space(), vm::build_space()) {
        (Some(r), Some(s)) => (r, s),
        _ => return (false, false, false),
    };
    let r_code = vm::map_stub_frame(
        root_r,
        USER_CODE_VA,
        stub_bytes!(stub_recv_exit_start, stub_recv_exit_end),
    );
    let r_stack = vm::map_user(root_r, USER_STACK_VA, true);
    let s_code = vm::map_stub_frame(
        root_s,
        USER_CODE_VA,
        stub_bytes!(stub_syscall_start, stub_syscall_end),
    );
    let s_stack = vm::map_user(root_s, USER_STACK_VA, true);
    if r_code.is_none() || r_stack.is_none() || s_code.is_none() || s_stack.is_none() {
        free_leaf(root_r, USER_STACK_VA, r_stack);
        free_leaf(root_r, USER_CODE_VA, r_code);
        free_leaf(root_s, USER_STACK_VA, s_stack);
        free_leaf(root_s, USER_CODE_VA, s_code);
        return (false, false, false);
    }

    const BODY: u64 = 0xB10C_CAFE;
    let mut engine = CapEngine::new(0xB10C, 1000);
    let caps = alloc::vec![engine.mint("ipc", "ipc.msg", Scope::All, Constraints::none())];
    // SAFETY: single-threaded; reset endpoint/flag state before any excursion.
    unsafe {
        *addr_of_mut!(ENDPOINT) = None;
        *addr_of_mut!(IPC_RECEIVED) = 0;
        *addr_of_mut!(IPC_RECV_BLOCKED) = false;
        *addr_of_mut!(IPC_BLOCK_MODE) = true;
    }
    set_trial(Trial {
        engine,
        store: Store::new(),
        caps,
        action: "ipc.msg",
        armed: false,
        expect_fault_va: 0,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });
    let mut recv_frame = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    recv_frame.regs[RAX] = SYS_RECV;
    recv_frame.regs[RDI] = 0;
    let mut send_frame = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    send_frame.regs[RAX] = SYS_SEND;
    send_frame.regs[RDI] = BODY;
    let mut sched = RoundRobin::new();
    sched.spawn(TaskId(0)); // receiver
    sched.spawn(TaskId(1)); // sender

    // Step 1 — receiver recv's the empty endpoint and must BLOCK.
    // SAFETY: root_r maps the running kernel.
    unsafe {
        vm::switch_to(root_r);
        resume_frame(&mut recv_frame as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let recv_blocked = unsafe { *addr_of!(IPC_RECV_BLOCKED) };
    if recv_blocked {
        sched.block(TaskId(0));
    }

    // Step 2 — sender sends; the kernel WAKES the blocked receiver, delivers the body into its rdi.
    // SAFETY: root_s maps the running kernel.
    unsafe {
        vm::switch_to(root_s);
        resume_frame(&mut send_frame as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let sent = unsafe { (*addr_of!(ENDPOINT)).is_some() };
    let send_woke_and_delivered = if sent && recv_blocked {
        let body = unsafe { (*addr_of_mut!(ENDPOINT)).take() }.unwrap_or(0);
        unsafe { *addr_of_mut!(IPC_RECEIVED) = body };
        recv_frame.regs[RDI] = body; // deliver into the woken receiver's rdi (its exit arg)
        sched.unblock(TaskId(0));
        body == BODY && sched.state(TaskId(0)) == Some(TaskState::Ready)
    } else {
        false
    };

    // Step 3 — resume the woken receiver: continues past its recv int 0x80 with rdi = body, then
    // EXITs reporting rdi — a reported magic == BODY proves it received across spaces.
    sched_report(0, false);
    // SAFETY: root_r maps the running kernel.
    unsafe {
        vm::switch_to(root_r);
        resume_frame(&mut recv_frame as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let (reported, exited) = unsafe {
        let s = &*addr_of!(SCHED);
        (s.last_magic, s.exited)
    };
    let receiver_resumed_with_body = exited && reported == BODY;

    unsafe { *addr_of_mut!(IPC_BLOCK_MODE) = false };
    take_trial();
    free_leaf(root_r, USER_STACK_VA, r_stack);
    free_leaf(root_r, USER_CODE_VA, r_code);
    free_leaf(root_s, USER_STACK_VA, s_stack);
    free_leaf(root_s, USER_CODE_VA, s_code);
    (
        recv_blocked,
        send_woke_and_delivered,
        receiver_resumed_with_body,
    )
}

/// Priority inheritance end-to-end on x86-64 (REQ-IPC-009) through the real blocking-IPC path — the
/// aarch64/RISC-V twin: a HIGH ring-3 receiver blocks on the endpoint a LOW task services; the blocked
/// HIGH donates its priority (`PriorityScheduler`) so the boosted LOW is dispatched ahead of a Ready
/// MEDIUM (inversion avoided), LOW services, and HIGH wakes. MEDIUM is a scheduler-only competitor.
/// Returns `(inversion_avoided, low_serviced, high_received)`.
fn run_priority_ipc() -> (bool, bool, bool) {
    let root_main = vm::active_root();
    let (root_h, root_l) = match (vm::build_space(), vm::build_space()) {
        (Some(h), Some(l)) => (h, l),
        _ => return (false, false, false),
    };
    let h_code = vm::map_stub_frame(
        root_h,
        USER_CODE_VA,
        stub_bytes!(stub_recv_exit_start, stub_recv_exit_end),
    );
    let h_stack = vm::map_user(root_h, USER_STACK_VA, true);
    let l_code = vm::map_stub_frame(
        root_l,
        USER_CODE_VA,
        stub_bytes!(stub_syscall_start, stub_syscall_end),
    );
    let l_stack = vm::map_user(root_l, USER_STACK_VA, true);
    if h_code.is_none() || h_stack.is_none() || l_code.is_none() || l_stack.is_none() {
        free_leaf(root_h, USER_STACK_VA, h_stack);
        free_leaf(root_h, USER_CODE_VA, h_code);
        free_leaf(root_l, USER_STACK_VA, l_stack);
        free_leaf(root_l, USER_CODE_VA, l_code);
        return (false, false, false);
    }

    const BODY: u64 = 0x9A9A_5C5C;
    const LOW: TaskId = TaskId(0);
    const MED: TaskId = TaskId(1);
    const HIGH: TaskId = TaskId(2);
    const EP: Endpoint = Endpoint(1);

    let mut engine = CapEngine::new(0x9A9A, 1000);
    let caps = alloc::vec![engine.mint("ipc", "ipc.msg", Scope::All, Constraints::none())];
    // SAFETY: single-threaded; reset endpoint/flag state.
    unsafe {
        *addr_of_mut!(ENDPOINT) = None;
        *addr_of_mut!(IPC_RECEIVED) = 0;
        *addr_of_mut!(IPC_RECV_BLOCKED) = false;
        *addr_of_mut!(IPC_BLOCK_MODE) = true;
    }
    set_trial(Trial {
        engine,
        store: Store::new(),
        caps,
        action: "ipc.msg",
        armed: false,
        expect_fault_va: 0,
        allowed: false,
        isolation_held: false,
        fault_va: 0,
    });
    let mut peng = CapEngine::new(0x00EE, 1000);
    let acq = peng.mint("sched", "ep.acquire", Scope::All, Constraints::none());
    let mut ps = PriorityScheduler::new("ep.acquire");
    ps.admit(LOW, Priority(1));
    ps.admit(MED, Priority(5));
    ps.admit(HIGH, Priority(10));
    let _ = ps.acquire(&peng, EP, LOW, &[acq]);

    let mut high_frame = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    high_frame.regs[RAX] = SYS_RECV;
    high_frame.regs[RDI] = 0;
    let mut low_frame = TrapFrame::new_user(USER_CODE_VA, USER_STACK_TOP, RFLAGS_COOP);
    low_frame.regs[RAX] = SYS_SEND;
    low_frame.regs[RDI] = BODY;

    // Step 1 — HIGH runs first and BLOCKS; it then WAITS on the endpoint LOW holds, donating to LOW.
    // SAFETY: root_h maps the running kernel.
    unsafe {
        vm::switch_to(root_h);
        resume_frame(&mut high_frame as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let high_blocked = unsafe { *addr_of!(IPC_RECV_BLOCKED) };
    if high_blocked {
        let _ = ps.wait(&peng, EP, HIGH, &[acq]);
    }

    // The inheritance decision: boosted LOW dispatched ahead of the Ready MEDIUM.
    let boosted = ps.effective_priority(LOW) == Priority(10);
    let picked = ps.schedule_next();
    let inversion_avoided = high_blocked && boosted && picked == Some(LOW);

    // Step 2 — run the dispatched LOW: it services the endpoint (sends), waking HIGH.
    let low_serviced = if picked == Some(LOW) {
        // SAFETY: root_l maps the running kernel.
        unsafe {
            vm::switch_to(root_l);
            resume_frame(&mut low_frame as *mut TrapFrame);
            vm::switch_to(root_main);
        }
        let sent = unsafe { (*addr_of!(ENDPOINT)).is_some() };
        if sent && high_blocked {
            let body = unsafe { (*addr_of_mut!(ENDPOINT)).take() }.unwrap_or(0);
            unsafe { *addr_of_mut!(IPC_RECEIVED) = body };
            high_frame.regs[RDI] = body; // deliver into the woken HIGH receiver's rdi
            let _ = ps.release(EP, LOW);
            body == BODY
        } else {
            false
        }
    } else {
        false
    };

    // Step 3 — HIGH resumes as highest-priority and receives the body across spaces.
    sched_report(0, false);
    // SAFETY: root_h maps the running kernel.
    unsafe {
        vm::switch_to(root_h);
        resume_frame(&mut high_frame as *mut TrapFrame);
        vm::switch_to(root_main);
    }
    let (reported, exited) = unsafe {
        let s = &*addr_of!(SCHED);
        (s.last_magic, s.exited)
    };
    let high_received = exited && reported == BODY;

    unsafe { *addr_of_mut!(IPC_BLOCK_MODE) = false };
    take_trial();
    free_leaf(root_h, USER_STACK_VA, h_stack);
    free_leaf(root_h, USER_CODE_VA, h_code);
    free_leaf(root_l, USER_STACK_VA, l_stack);
    free_leaf(root_l, USER_CODE_VA, l_code);
    (inversion_avoided, low_serviced, high_received)
}

/// Shared VA for the grant-table test — an unused page in the user 1 GiB PDPT slot (below 4 GiB, as
/// the ring-3 code segment's `iret` limit requires), distinct from the code/stack/private VAs.
const SHARED_VA: u64 = USER_CODE_VA + 0x5000;

/// Prove the zero-copy shared-memory grant-table (REQ-IPC-008) through the REAL x86-64 PML4 MMU path,
/// exactly as the aarch64 (TTBR0) and RISC-V (satp) backends do — the shared `GrantTable` is the
/// arch-independent authority/lifecycle layer; THIS target's `vm.rs` performs the actual page
/// mapping. Proves, live:
///   * a `memory.share` grant maps ONE physical frame into TWO distinct process PML4 address spaces,
///     so both resolve the SAME physical frame — zero-copy across address spaces;
///   * establishing the grant is capability-gated (no `memory.share` ⇒ no grant, nothing mapped);
///   * revoking the grant unmaps the grantee's page while leaving the grantor's intact.
///
/// Returns `(cap_gated, shared_across_spaces, revoke_unmaps)`.
fn run_shared_memory() -> (bool, bool, bool) {
    let (root_a, root_b) = match (vm::build_space(), vm::build_space()) {
        (Some(a), Some(b)) => (a, b),
        _ => return (false, false, false),
    };
    let shf = match frames::alloc_zeroed() {
        Some(f) => f,
        None => return (false, false, false),
    };
    let pa = shf.addr() as u64;

    let mut engine = CapEngine::new(0x5EED, 1000);
    let share_cap = engine.mint("proc-a", "memory.share", Scope::All, Constraints::none());
    let mut gt = GrantTable::new("memory.share");
    let region = gt.create_region("proc-a", pa, frames::FRAME_SIZE);

    // (cap_gated) Fail-closed without the capability; authorized with it.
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
    let granted = gt.share(
        &engine,
        region,
        "proc-a",
        "proc-b",
        ShareMode::ReadWrite,
        &[share_cap],
    );
    let cap_gated = denied && granted.is_ok();

    // Map the ONE frame into BOTH process PML4 spaces at the shared VA (ring-3 writable).
    let mapped = granted.is_ok()
        && vm::map_user_frame(root_a, SHARED_VA, pa, true)
        && vm::map_user_frame(root_b, SHARED_VA, pa, true);

    // (shared_across_spaces) Both distinct roots translate the shared VA to the SAME frame.
    let shared_across_spaces = mapped
        && root_a != root_b
        && vm::translate_in(root_a, SHARED_VA) == Some(pa)
        && vm::translate_in(root_b, SHARED_VA) == Some(pa);

    // (revoke_unmaps) Revocation PATH: consult the grant-table's revoke authority, and ONLY on
    // success tear down the grantee's mapping — the unmap is a consequence of a successful revoke,
    // not unconditional. The grantor keeps its own access.
    let grant_id = granted.unwrap_or(0);
    let revoke_unmaps = if gt.revoke(grant_id) {
        vm::unmap_user(root_b, SHARED_VA);
        vm::translate_in(root_b, SHARED_VA).is_none()
            && vm::translate_in(root_a, SHARED_VA) == Some(pa)
    } else {
        false
    };

    vm::unmap_user(root_a, SHARED_VA);
    frames::free(shf);

    (cap_gated, shared_across_spaces, revoke_unmaps)
}

// Register probes (ADR-330): each is a whole program. `probe EXPECTED` opens one, `done` exits
// with rdi.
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
    mov     eax, 3
    int     0x80
8803:
    jmp     8803b
8802:
.endm
.balign 8
.equ RFLAGS_DF_AC_ID, (1 << 10) | (1 << 18) | (1 << 21)
.global reg_probes_start
reg_probes_start:
// Every general register, the data selectors and DF, AC, ID, written by one program.
    probe 0x55
    mov     eax, 3
    mov     ds, eax
    mov     es, eax
    mov     fs, eax
    mov     gs, eax
    .irp r,rbx,rcx,rdx,rbp,rsi,r8,r9,r10,r11,r12,r13,r14,r15
    mov     \r, 0x55
    .endr
    pushfq
    or      qword ptr [rsp], RFLAGS_DF_AC_ID
    popfq
    mov     edi, 0x55
    done
// ... and read by the next.
    probe 0
    .irp r,rbx,rcx,rdx,rbp,r8,r9,r10,r11,r12,r13,r14,r15
    or      rax, \r
    .endr
    mov     rdi, rax
    done
    probe 0
    mov     edi, ds
    .irp s,es,fs,gs
    mov     eax, \s
    or      edi, eax
    .endr
    done
    probe 0
    pushfq
    pop     rdi
    and     edi, RFLAGS_DF_AC_ID
    done
// Performance counters, debug registers, the segment bases, the fast system calls and the
// descriptor table registers are refused.
    probe -1
    xor     ecx, ecx
    rdpmc
    done
    probe -1
    mov     rax, dr0
    done
    probe -1
    rdfsbase rax
    done
    probe -1
    wrfsbase rax
    done
    probe -1
    syscall
    done
    probe -1
    sysenter
    done
// ... where the CPU has UMIP (-2 = NEEDS_UMIP).
    probe -2
    sgdt    [rsp - 16]
    done
    probe -2
    sidt    [rsp - 16]
    done
    probe -2
    str     edi
    done
    probe -2
    sldt    edi
    done
    probe -2
    smsw    edi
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

const IA32_SYSENTER_CS: u32 = 0x174;
const IA32_EFER: u32 = 0xC000_0080;
const EFER_SCE: u64 = 1;
const CR4_PCE: u64 = 1 << 8;
const CR4_UMIP: u64 = 1 << 11;
const CR4_FSGSBASE: u64 = 1 << 16;
/// CPUID.(EAX=7,ECX=0):ECX, the UMIP feature.
const CPUID_UMIP: u32 = 1 << 2;

/// A probe record that asks for refusal only where [`has_umip`] (`probe -2` above).
const PROBE_NEEDS_UMIP: u64 = u64::MAX - 1;

fn has_umip() -> bool {
    core::arch::x86_64::__cpuid_count(7, 0).ecx & CPUID_UMIP != 0
}

/// Close what firmware may have left open to ring 3 (ADR-330), before the first program: `syscall`
/// and `sysenter` (there is one door, `int 0x80`), `rdpmc`, the FS/GS base instructions, and,
/// where the CPU has UMIP, the reads of the descriptor table addresses. Ring 3 can change none of
/// this back. Programs run on the boot processor only.
fn close_ring3_extras() {
    // SAFETY: the kernel uses neither fast system call, RDPMC nor FSGSBASE, and UMIP restricts
    // ring 3 only; the MSRs and CR4 bits are architectural, and UMIP is set only where reported.
    unsafe {
        let mut efer = x86_64::registers::model_specific::Msr::new(IA32_EFER);
        efer.write(efer.read() & !EFER_SCE);
        x86_64::registers::model_specific::Msr::new(IA32_SYSENTER_CS).write(0);
        let cr4: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
        let umip = if has_umip() { CR4_UMIP } else { 0 };
        core::arch::asm!("mov cr4, {}", in(reg) (cr4 & !(CR4_PCE | CR4_FSGSBASE)) | umip,
            options(nomem, nostack));
    }
}

/// Leave the canary in `xmm0` and `mm0` with the unit open: what a program must not see
/// (ADR-325). `resume_frame` has to close it again.
fn plant_canaries() {
    // SAFETY: the kernel is built without SSE or MMX code, so none of these registers is live.
    unsafe {
        core::arch::asm!("clts", "movq xmm0, {v}", "movq mm0, {v}",
            v = in(reg) kernel_core::elf::FP_KERNEL_CANARY, options(nomem, nostack))
    };
}

/// Prove the ring-3 boundary + multitasking invariants live. `Ok(n)` all passed; `Err((idx,name))`.
pub fn selftest() -> Result<u32, (u32, &'static str)> {
    close_ring3_extras();
    // Mask interrupts for the whole suite, THEN repoint the vectors (advisor: a tick landing
    // between repoint and mask would hit the context-switch entry with a stale CURRENT_FRAME).
    x86_64::instructions::interrupts::disable();
    install_entries();

    // On the ring0->ring3 iret the CPU revalidates DS/ES/FS/GS against the new CPL. FS/GS still hold
    // OVMF's stale 0x30 selector (which now indexes our TSS descriptor's upper half); null the data
    // segments up front — in 64-bit mode their bases are ignored, so kernel data access is unaffected.
    // SAFETY: single-core; long mode ignores DS/ES/FS/GS bases.
    unsafe {
        core::arch::asm!(
            "xor ax, ax",
            "mov ds, ax",
            "mov es, ax",
            "mov fs, ax",
            "mov gs, ax",
            out("ax") _,
            options(nostack, preserves_flags)
        );
    }

    // Precondition (advisor): a freshly-built space must leave the user region UNMAPPED, so the
    // isolation proofs are real rather than silently sharing OVMF's identity map. `build_space`
    // privatizes the user PDPT slot, so this holds even though OVMF identity-maps 1..2 GiB. Fail loud.
    match vm::build_space() {
        Some(probe) if vm::translate_in(probe, USER_CODE_VA).is_none() => {} // private — good
        _ => {
            kprintln!("[usermode] FATAL: built space does not privatize the user region");
            usermode_fatal(110);
        }
    }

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

    // 1 — a ring-3 process with NO capability cannot cross the boundary: syscall denied, no effect.
    let (allowed, events) = run_syscall(false);
    check!(
        !allowed && events == 0,
        "ring3: uncapable process — syscall denied at the boundary, zero effect"
    );

    // 2 — a capability-granted ring-3 process performs EXACTLY the authorized effect (one event).
    let (allowed, events) = run_syscall(true);
    check!(
        allowed && events == 1,
        "ring3: capable process — syscall authorized via the same CapEngine, one event recorded"
    );

    if BRINGUP_CORE_ONLY {
        return Ok(n);
    }

    // 3 — hardware isolation: a ring-3 read of a supervisor-only page faults and is contained.
    let (held, fault_va) = run_isolation();
    check!(
        held && fault_va == VA_SUP,
        "ring3: read of a supervisor-only page faults — address-space isolation holds"
    );

    // 4 & 5 — per-process address spaces: a page private to process A is reachable by A but NOT by
    // process B at the SAME virtual address (each process has its own PML4 space).
    let (a_reached, b_isolated, b_fault_va) = run_cross_process_isolation();
    check!(
        a_reached,
        "ring3: process A reaches a page in its own address space (mapped VA resolves)"
    );
    check!(
        b_isolated && b_fault_va == VA_P,
        "ring3: process B cannot reach A's page at the same VA — per-process isolation holds"
    );

    // 6, 7 & 8 — cooperative multitasking with per-task address spaces: two ring-3 tasks in
    // SEPARATE PML4 spaces context-switch via yield under a round-robin scheduler, each resuming
    // with full register state, and the two tasks occupy genuinely distinct address spaces.
    let (order_ok, magic_ok, spaces_distinct) = run_scheduler();
    check!(
        order_ok,
        "ring3: round-robin scheduler runs two tasks (each in its own space) A,B,A,B,... to completion"
    );
    check!(
        magic_ok,
        "ring3: each task resumes with its own magic at the shared VA — full context + per-slice CR3 switch"
    );
    check!(
        spaces_distinct,
        "ring3: the two scheduled tasks occupy distinct PML4 address spaces"
    );

    // The resident risk advisor is consulted about REAL ring-3 tasks, not only about the
    // commissioning workload (REQ-ML-003, ADR-056). Same address spaces, same trap frames, same
    // `resume_frame` + CR3 switch as the round-robin run above.
    let (advised_ran, advised_magic, both_advised) = run_advised_scheduler();
    check!(
        advised_ran,
        "ring3: two REAL ring-3 tasks admitted through the resident advisor each get every slice and exit"
    );
    check!(
        advised_magic,
        "ring3: the full register file survives each context switch under the advised scheduler too"
    );
    check!(
        both_advised,
        "ring3: the advisor was consulted once per real user-mode task — a live spawn reaches the model"
    );

    // 9 & 10 — timer-driven (involuntary) preemption: two non-yielding ring-3 tasks are preempted
    // by the PIT IRQ0 and round-robined; each resumes with its progress counter intact.
    let (preempt_fair, preempt_progress) = run_preemptive();
    check!(
        preempt_fair,
        "ring3: PIT IRQ0 preempts two non-yielding tasks — scheduler round-robins both"
    );
    check!(
        preempt_progress,
        "ring3: each task's register counter advances across timer preemptions — state preserved"
    );

    // 11, 12 & 13 — capability-secure kernel IPC (gap register Issue 2): a message crosses from one
    // ring-3 process to another in a DIFFERENT PML4 space only through the kernel endpoint, gated by
    // the same CapEngine; an uncapable sender/receiver is denied fail-closed.
    let (delivered, send_denied, recv_denied) = run_ipc();
    check!(
        delivered,
        "ring3: capability-secure IPC — message delivered kernel-mediated across distinct address spaces"
    );
    check!(
        send_denied,
        "ring3: IPC send without the ipc.send capability is denied — endpoint untouched (fail-closed)"
    );
    check!(
        recv_denied,
        "ring3: IPC recv without the ipc.recv capability is denied — queued message intact (fail-closed)"
    );

    // 14, 15 & 16 — zero-copy shared memory (gap register Issue 2 / REQ-IPC-008): a memory.share
    // grant maps ONE physical frame into TWO distinct PML4 address spaces (zero-copy across AS),
    // establishing it is capability-gated (fail-closed), and revocation unmaps the grantee's page.
    let (cap_gated, shared_across_spaces, revoke_unmaps) = run_shared_memory();
    check!(
        cap_gated,
        "ring3: shared-memory grant is capability-gated — no memory.share ⇒ no grant, nothing mapped (fail-closed)"
    );
    check!(
        shared_across_spaces,
        "ring3: grant-table maps one frame into two distinct PML4 spaces — zero-copy shared memory across address spaces"
    );
    check!(
        revoke_unmaps,
        "ring3: a successful grant revoke gates the unmap of the grantee's page; the grantor keeps access"
    );

    // 17, 18 & 19 — real BLOCKING IPC (REQ-IPC-010): recv on empty BLOCKS, send WAKES + delivers
    // across PML4 spaces, the woken receiver RESUMES past its int 0x80 with the body in rdi + reports.
    let (recv_blocked, send_woke, receiver_resumed) = run_blocking_ipc();
    check!(
        recv_blocked,
        "ring3: recv on an empty endpoint BLOCKS the receiver — it is descheduled (kernel_core::sched)"
    );
    check!(
        send_woke,
        "ring3: a send WAKES the blocked receiver (unblock ⇒ Ready) and delivers the body across spaces"
    );
    check!(
        receiver_resumed,
        "ring3: the woken receiver RESUMES past its int 0x80 with the body in rdi and exits reporting it"
    );

    // 20, 21 & 22 — priority inheritance end-to-end (REQ-IPC-009): a blocked HIGH donates to the LOW
    // endpoint holder, so the boosted LOW is dispatched over a Ready MEDIUM; LOW services, HIGH wakes.
    let (inversion_avoided, low_serviced, high_received) = run_priority_ipc();
    check!(
        inversion_avoided,
        "ring3: blocked HIGH donates to the LOW endpoint holder — scheduler dispatches boosted LOW over Ready MEDIUM"
    );
    check!(
        low_serviced,
        "ring3: the boosted LOW runs and services the endpoint (sends), waking HIGH"
    );
    check!(
        high_received,
        "ring3: HIGH resumes as highest-priority and receives the body across address spaces"
    );

    // The supervisor's POLICY, asserted on every target so `conformance.sh` can require it (REQ-REL-002):
    // a user fault terminates that task, a kernel fault escalates. Checked on a scratch supervisor so the
    // live one's counters stay meaningful for the end-to-end proof immediately below.
    {
        use kernel_core::faultclass::{classify, from_x86_error_code, verdict};
        use kernel_core::sched::TaskId;
        use kernel_core::supervisor::{Supervisor, SupervisorAction, TerminationReason};
        let mut probe = Supervisor::new();
        let user = from_x86_error_code(0b100);
        let ukind = classify(&user);
        let contained = probe.on_fault(Some(TaskId(1)), ukind, verdict(ukind));
        let kernelf = from_x86_error_code(0b011);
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
    }

    // Kill the task, keep the system (REQ-REL-002, ADR-042). A ring-3 task faults at an address it never
    // declared: the supervisor must terminate THAT task, the boot must continue past it, and a later task
    // must still run — which is the difference between detecting a bad access and surviving one.
    {
        let before = supervisor().terminated();
        let dead = run_unexpected_fault();
        check!(
            dead != 0 && supervisor().terminated() == before + 1,
            "supervisor: an undeclared ring-3 fault terminates exactly one task (the boot continues past it)"
        );
        check!(
            !supervisor().may_run(kernel_core::sched::TaskId(dead))
                && matches!(
                    supervisor().reason(kernel_core::sched::TaskId(dead)),
                    Some(kernel_core::supervisor::TerminationReason::Fault(_))
                ),
            "supervisor: the dead task may never run again, and the recorded reason is the fault"
        );
        check!(
            supervisor().escalations() == 0,
            "supervisor: a USER fault was contained, not escalated (kernel bugs stay fatal)"
        );
        // And the system really is still usable: another ring-3 excursion runs to completion afterwards.
        let (held, _va) = run_isolation();
        check!(
            held,
            "supervisor: a later ring-3 task still runs and proves its own invariant after the kill"
        );
    }

    // ---- ALET-P1-009 (`fuzz` half): the trap assembly really does move every register ----------
    // The const-assert block pins the frame's LAYOUT. This pins the trap path's BEHAVIOR over that
    // layout, which no static assertion can: a save/restore pair that swapped two registers
    // consistently would satisfy every offset assert and still corrupt every task it interrupts.
    {
        let (checks, mismatch, frame_sane) = run_register_roundtrip();
        check!(
            checks == 2,
            "trapframe: the task trapped, was resumed, and trapped AGAIN — save and restore both ran"
        );
        check!(
            mismatch == 0,
            "trapframe: all 15 ring-3 registers arrive in the slots the const-asserts name, and survive the resume"
        );
        check!(
            frame_sane,
            "trapframe: the saved CS/SS still name ring 3, RFLAGS stays architecturally valid, RSP stays in the user stack"
        );
    }

    // ---- ALET-P1-011: the ENTRY paths themselves, attacked from ring 3 -------------------------
    // `kernel_core::faultclass` is already swept exhaustively on the host — every x86 error code,
    // every EC/DFSC pair, every `scause`. What that proves is that the CLASSIFIER is fail-closed.
    // It says nothing about whether a real illegal opcode or a real privileged instruction executed
    // at CPL 3 reaches a handler at all, arrives with the right privilege reading, and is contained
    // rather than escalated. Two vectors that were fatal catch-alls until this point now take a
    // deliberate hit each, and are handed straight back afterwards.
    {
        // SAFETY: single-core, IF=0 for the whole suite; the entries are the asm stubs above.
        unsafe {
            idt::install_ring3_fault_traps(
                addr_of!(isr_ud_entry) as u64,
                addr_of!(isr_gp_entry) as u64,
            );
        }

        let before = supervisor().terminated();
        let ud_task = run_entry_attack(stub_bytes!(stub_ud_start, stub_ud_end));
        check!(
            ud_task != 0
                && supervisor().terminated() == before + 1
                && !supervisor().may_run(kernel_core::sched::TaskId(ud_task)),
            "entry: a ring-3 ILLEGAL OPCODE (#UD) reaches vector 6 and terminates exactly that task"
        );

        let before_gp = supervisor().terminated();
        let gp_task = run_entry_attack(stub_bytes!(stub_gp_start, stub_gp_end));
        check!(
            gp_task != 0
                && supervisor().terminated() == before_gp + 1
                && !supervisor().may_run(kernel_core::sched::TaskId(gp_task)),
            "entry: a ring-3 PRIVILEGED instruction (#GP) reaches vector 13 and terminates exactly that task"
        );

        check!(
            supervisor().escalations() == 0,
            "entry: neither adversarial entry escalated — a user fault stays a user fault on every vector"
        );

        // The safety net goes back up before anything else runs. A #UD in kernel space must be
        // fatal again; leaving the containment path installed would make a kernel bug look survivable.
        idt::restore_fatal_traps();

        // ...and the machine is still usable after being attacked twice through two different vectors.
        let (held, _va) = run_isolation();
        check!(
            held,
            "entry: after #UD and #GP were both contained, a later ring-3 task still runs to completion"
        );
    }

    let (_denied_info, denied_allowed) = run_process_info(false);
    check!(
        !denied_allowed,
        "process-info: no process.inspect capability is denied at the ring-3 boundary"
    );
    let (granted_info, granted_allowed) = run_process_info(true);
    let (terminated, escalations) = kernel_core::syscall::unpack_process_info(granted_info);
    check!(
        granted_allowed
            && (terminated as usize, escalations as usize)
                == (supervisor().terminated(), supervisor().escalations()),
        "process-info: capability-bound ring-3 query returns live supervisor counters"
    );

    // IPC across address spaces, timed (ADR-179). The number is REPORTED, never gated (it is an
    // emulator's); what is gated is that every body crossed intact and the heap did not move.
    let (crossed, ns_per_rt, grown) = run_ipc_pingpong(IPC_BENCH_ROUND_TRIPS);
    crate::kprintln!(
        "[bench] ipc: {} cross-address-space round trips | {} ns/round-trip (4 ring-3 entries, 4 syscall traps, 8 CR3 writes each) | heap +{} B",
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
            run_program_contained(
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
            run_program_contained(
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
            run_program_contained(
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
                .and_then(|p| run_program_contained(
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
                    run_program_contained(p, a, svc, PROGRAM_SLICES)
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
                        tick_jobs(&mut svc, &mut |id, _, run| {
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
                run_program_contained(
                    &p,
                    b"",
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            })
        };
        // Below the code pages, straddling the last page's end, and past the copy budget: a
        // program's window is its code pages, its stack and (if it has one) its data page.
        let refused = [(cv - 0x1000, 8), (PROGRAM_STACK_TOP - 4, 8), (cv, 65_537)]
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
                    run_program_contained(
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
            run_program_contained(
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
        // A divide by zero (#DE, vector 0) - a vector the ring-3 suite never needed before.
        let de = build(t, &[0x48, 0x31, 0xc9, 0x48, 0xf7, 0xf1, 0xeb, 0xfe]);
        let before_de = supervisor().terminated();
        let divided = judge(&de, t).ok().and_then(|p| {
            run_program_contained(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        check!(
            divided.is_some_and(|r| r.terminated.is_some())
                && supervisor().terminated() == before_de + 1,
            "run: a ring-3 DIVIDE BY ZERO (#DE) is terminated by the supervisor, not fatal"
        );
        // A program that never yields (ADR-203): the timer ends every slice, the budget ends it.
        let spin = build(t, spin_code(t.machine));
        let spun = judge(&spin, t).ok().and_then(|p| {
            run_program_contained(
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
            run_program_contained(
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
            (Ok(s), Ok(h), Ok(f)) => with_ring3_traps(|| {
                run_programs(
                    &[(&s, b""), (&h, b""), (&f, b"")],
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            }),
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
            with_ring3_traps(|| {
                tick_jobs(&mut kernel_core::progout::NoServices, &mut |id, _, run| {
                    ended = Some((id, run.clone()))
                })
            });
            turns += 1;
        }
        let foreground = judge(&hello, t).ok().and_then(|p| {
            with_ring3_traps(|| {
                run_program(
                    &p,
                    b"",
                    &mut kernel_core::progout::NoServices,
                    PROGRAM_SLICES,
                )
            })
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
            tick_jobs(&mut kernel_core::progout::NoServices, &mut |id, _, run| {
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
                run_program_contained(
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
        for (i, (mut expected, code)) in register_probes(probe_table()).enumerate() {
            if expected == PROBE_NEEDS_UMIP {
                if !has_umip() {
                    kprintln!("  [regs] probe {} not judged: this CPU has no UMIP", i);
                    continue;
                }
                expected = kernel_core::elf::PROBE_REFUSED;
            }
            let ran = judge(&build(t, code), t).ok().and_then(|p| {
                run_program_contained(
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
        // Ring 3 can set the direction flag, and no interrupt gate clears it: a kernel that kept
        // it would copy the program's own line backwards.
        let mut std_hello = alloc::vec![0xfd]; // std
        std_hello.extend_from_slice(hello_code(t.machine));
        let ran = judge(&build(t, &std_hello), t).ok().and_then(|p| {
            run_program_contained(
                &p,
                b"",
                &mut kernel_core::progout::NoServices,
                PROGRAM_SLICES,
            )
        });
        clean &= ran.is_some_and(|r| {
            r.exited && r.status == HELLO_STATUS && r.output == kernel_core::elf::HELLO_LINE
        });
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
                        run_program_contained(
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
