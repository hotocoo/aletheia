# ADR-315 — Programs run together run on several harts

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-SMP-006 (new)
**Builds on:** ADR-212 (programs run together), ADR-283 (the crew), ADR-285 (an idle core halts),
ADR-293 (Ctrl-C).

## Context

`together` took turns on the boot processor while the other processors waited. The user path was
written for one processor: its state is in statics with no lock.

| Target | Single-owner state of the user path |
|---|---|
| all three | `CURRENT` (the trial), `SCHED` (exit and preempt flags), `CURRENT_TASK`, `SUPERVISOR`, `PROCESS_INFO_RESULT`, `PROGRAM_GRANT`, `PROGRAM_WINDOW_NOW`, `PROGRAM_OUT`, `PENDING_{FS,BRK,SLEEP,PRESENT,POLL}`, `ENDPOINT`, `IPC_*`, `JOBS`, `TIMER_IRQS`, the frame allocator's `OWNER_STATE` and `SCRATCH` |
| riscv64 | `KERNEL_CTX` (kernel stack and callee-saved registers of the one resume) |
| aarch64 | `KERNEL_CTX`, `TCBS`; `tpidr_el1` is the frame pointer in `usermode.rs` and the CPU number in `smp.rs` |
| x86-64 | `KERNEL_CTX`, `CURRENT_FRAME`, `TCBS`, one `TSS` with one `KSTACK`, the slice timer (PIT) wired to the boot processor |

## Decision

RISC-V only. Its per-hart state is already in CSRs (`sscratch`, `stvec`, `sie`, `satp`, the SBI
timer), so only `KERNEL_CTX` had to move.

* **Only user instructions run in parallel.** A run goes in rounds (`kernel_core::gang`). The boot
  hart picks up to one program per hart, each hart runs its program until the first trap, and the
  boot hart then serves the traps one at a time, in the order picked, through the handler and the
  run loop that were there before. Every static above keeps one owner; the namespace, the network,
  the console and the desktop are reached from the boot hart only, while the program is off every
  hart.
* **The resume context is in the frame**, so each resume has its own and `KERNEL_CTX` is gone. A
  frame marked `away` makes the handler note `scause` and `stval` and return, touching nothing else.
* **The harts are the crew's** (ADR-283). Parts are taken, not assigned: a hart that does not
  answer costs at most `ROUND_WAIT_NS` in a round and the others take its program. A hart that
  takes a program and never comes back is the crew's `stuck` case: the machine stops and says so.
* **Frames and address spaces.** `Crew::run` returns only when every part is finished, and a part
  ends after its hart has switched back to the kernel's `satp`. Every `satp` write fences the whole
  TLB and no table of a program changes while it is on a hart (growth is mapped between rounds), so
  no shootdown is needed. `fence.i` before the resume, because the boot hart wrote the code.
* **ADR-285 holds.** A hart leaves a round with its timer off and its `sie` and `stvec` restored.
* **Ctrl-C and budgets** are judged between rounds; a slice is about 5 ms.

## Proof

* Host (`kernel-core/tests/gang.rs`): a round never holds a program twice and narrow rounds rotate
  fairly; a sleeping member costs the wait and not the programs; 300 rounds against members joining
  and leaving run every program exactly once, never twice at the same time.
* Boot, riscv64, `-smp 4` (`[usersmp]`, 6 invariants): two spinners run on two harts in one round,
  by the kernel's per-hart slice count; a store into code and a load from kernel memory faulting off
  the boot hart each cost only that program, with spinners beside them; every frame and heap byte
  returns; a program left alone after a round is still preempted; every hart idles with the
  same `sie` and `stvec` as before and no pending timer.
* Live console, riscv64 (`scripts/console-e2e.sh`): `together` with the harts in the crew, its
  finishing order, and Ctrl-C on four spinners. That leg does not tell the harts apart: it passes on
  one hart too.

## What this is not

* **Not aarch64 or x86-64.** Both still run every program on the boot processor.
* **Not independent scheduling.** A round waits for its slowest slice, so a program that traps at
  once waits out the others' slices before it is served. No migration policy, no affinity.
* **Not for `run` or `start`.** One program and background jobs stay on the boot hart.
* **Not simultaneity under single-threaded emulation**, where harts interleave. The proof is that
  both programs run on different harts within one round, not a speed or an instant.
* Floating-point registers were neither saved nor cleared between programs; ADR-325 denies them.
