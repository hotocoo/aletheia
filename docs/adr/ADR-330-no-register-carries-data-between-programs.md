# ADR-330 — No register carries data from one program to the next

**Status:** Accepted (2026-12-24)
**Requirements:** REQ-SEC-007 (new)
**Builds on:** ADR-202 (a fault costs its program), ADR-315 (programs on several harts),
ADR-325 (floating-point and vector registers).

## Context

ADR-325 named one more channel: aarch64 `TPIDR_EL0`. Hostile pair programs showed it, and a probe
of the rest of each target's user-visible state found more. These statements hold for the CPU
models the gates use: `cortex-a72`, `rv64`, and for x86-64 `qemu64,+smep`; the x86-64 boot gate
alone adds `+umip,+fsgsbase`. A CPU without UMIP says so and does not judge the five table reads.

| State | Before | Now |
|---|---|---|
| aarch64 `TPIDR_EL0` | **leak**: the trap entry used it as scratch, so it held the last trapping program's `x0`, and a program's own value never survived a trap | the program's own: saved in the frame, zero for a new one |
| aarch64 `TPIDRRO_EL0` | readable; nothing wrote it | zero |
| aarch64 counters, timers (`CNTKCTL_EL1`), PMU (`PMUSERENR_EL0`) | refused, by reset values only | written 0 on every entry |
| aarch64 debug channel (`MDSCR_EL1.TDCC`) | **open** (`mdscr=0`); reads 0 on QEMU | refused |
| aarch64 `x0..x30`, `SP_EL0`, NZCV, DAIF, exclusive monitor, `TPIDR2_EL0` | already safe: saved or set per frame, cleared by `eret`, refused | covered |
| riscv64 `x1..x31` incl. `tp`, `gp` | already safe: saved and loaded per frame | covered |
| riscv64 counters (`scounteren`) | already `TM` only, by firmware | written `TM` on every entry, on every hart |
| riscv64 load reservation | cleared by QEMU on a trap; the architecture does not require it | `sc.d` on every entry |
| x86-64 general registers, RFLAGS | already safe: saved per frame | covered |
| x86-64 `DS`, `ES`, `FS`, `GS` | **leak**: a selector one program loaded, the next read | null on every entry |
| x86-64 `sgdt`, `sidt`, `str`, `sldt`, `smsw` | **kernel values readable** | refused: `CR4.UMIP`, where the CPU has it |
| x86-64 `DF` | **the kernel inherited it**: `std; int 0x80` corrupted kernel copies and the boot never ended | `cld` on every entry |
| x86-64 `syscall`, `sysenter`, `rdpmc`, FSGSBASE, debug registers | already refused (`EFER.SCE=0`, `SYSENTER_CS=0`, `CR4.PCE=0`, `FSGSBASE=0`), as firmware left them | cleared by the kernel before the first program |

A full sweep from user mode, once, over every aarch64 `MRS`/`MSR` encoding with `op1=3` and every
riscv64 user CSR number found no other writable register.

## Decision

Save what a program may rely on across preemption (`TPIDR_EL0`, already true of `tp` and `gp`).
Refuse or zero the rest. State ring 3 cannot change back is closed once (`close_ring3_extras`);
state it can change is reset on the entry path.

## Proof

Boot, all three targets (`[usermode]`, one invariant): probe programs, each saying what it may see:
exit with an exact value, or be refused. The kernel first opens what it can and leaves a mark.
x86-64 also runs the seeded `hello` with `std` in front and requires its line unchanged.
riscv64, several harts (`[usersmp]`, one invariant): `rdcycle` is refused off the boot hart.

Each invariant was seen failing with its fix removed: the values above came out, and on x86-64
without `cld` the boot hung.

## What this is not

* **Not timing.** `time` stays readable on riscv64 and `rdtsc`, `rdtscp` (with `TSC_AUX`) on x86-64.
  High-resolution timing and the cache and predictor channels are out of scope.
* **Not proved by a gate failing:** the riscv64 reservation and the x86-64 `syscall`, `sysenter`,
  FSGSBASE and `rdpmc` closures; the gates' firmware already left them closed.
* **Not other CPUs.** SVE, SME, pointer authentication keys, activity monitors and the RISC-V vector
  unit are not on these models. UMIP is absent on some CPUs, where the table addresses stay readable.
* **Not the x86-64 ring-0 fault path:** `#PF` from the kernel during the ring-3 suite is still taken
  for the task's own.
