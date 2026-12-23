# ADR-325 — No program reaches a floating-point or vector register

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-SEC-006 (new)
**Builds on:** ADR-202 (a fault costs its program), ADR-315 (programs on several harts).

## Context

No target saves, restores or clears floating-point or vector registers. State before this decision,
read on the boot CPU under each gate's QEMU:

| Target | Register | User mode could |
|---|---|---|
| riscv64 (`-cpu rv64`) | `sstatus=0x8000000200006020`: FS = Dirty, on every hart printed | read and write `f0..f31` and `fcsr`: **a leak** |
| x86-64 (OVMF) | `cr0=0x80010033` (TS = 0), `cr4=0x100668` (OSFXSR, no OSXSAVE) | read and write x87, MMX, XMM, MXCSR: **a leak**; AVX was `#UD` |
| aarch64 (`cortex-a72`) | `CPACR_EL1=0` | nothing: already denied, but only by the reset value, which the architecture leaves unknown |

Who uses these registers: no code. The three kernel images disassemble without a floating-point or
vector instruction (aarch64 and x86-64 are softfloat targets; riscv64gc could emit them and does
not; inference is integer). The x86-64 and aarch64 userland targets are softfloat; the riscv64
programs, compiled to assembly, hold no floating-point instruction. A linear disassembly of the
shipped riscv64 programs does show `fld` and other floating-point mnemonics: rebuilt with a linker
map (byte-identical to the shipped files), every one of them is at or above the first `.rodata`
input, which the linker script places inside `.text`. They are data; there is none in code.

## Decision

Deny, do not save. Saving and restoring would move state that no compiled code has, on every switch
and on every hart. Each use is an ordinary user exception and costs only that program (ADR-202).
Because no program and no kernel code can write the registers, nothing needs to be zeroed: what
firmware left in them stays unreadable, and crew work (ADR-283) leaves nothing.

* **riscv64:** `make_frame` clears `sstatus.FS` and `sstatus.VS`. Every entry to U-mode is a `sret`
  that loads the frame's `sstatus`, on any hart.
* **x86-64:** `resume_frame` sets `CR0.TS` and `MP` before each `iretq`: x87, MMX, SSE and AVX
  raise `#NM`, or `#UD` where the feature is off. Ring 3 cannot clear them.
* **aarch64:** `resume_frame` writes `CPACR_EL1 = 0` before each `eret` (FP, SIMD, SVE, SME, `FPCR`,
  `FPSR`).

## Proof

Boot, all three targets (`[usermode]`, one invariant): the kernel turns the unit on and leaves a
canary in the first register; hostile programs read it, write their own value, read again, and try
the other ways in (status registers, upper halves, x87, MMX). None exits; each is terminated.
riscv64, several harts (`[usersmp]`, one invariant): every hart plants the canary in its own
registers and the reader faults off the boot hart.

With the denial removed, each fails and prints what came out: the canary (`0x4a1e7e1a5ec2e701`) and
the other program's `0x55` on all three; on x86-64 also the canary through `mm0` and MXCSR
`0x1f80`; the several-harts invariant fails too.

## What this is not

* **Not floating point for programs.** A program that needs it is terminated. Adding it means saving,
  restoring and zeroing that state per program, on every hart.
* **A kernel that starts using these registers** must turn them on for itself: after the first
  program, riscv64 leaves `FS` Off and x86-64 leaves `TS` set, so such code would fault loudly.
* **Not a proof for the RISC-V vector unit or SVE:** the gates' CPU models have neither.
* **Not the other register channels.** aarch64 leaves `TPIDR_EL0` readable and writable from EL0 and
  does not clear it between programs.
