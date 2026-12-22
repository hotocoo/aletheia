# ADR-293: Ctrl-C ends a blocking run

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-USER-020 (new)
**Builds on:** ADR-180 (the console's input ring), ADR-212 (`together`), ADR-287 (a waiting program
sleeps).

## Context

The console waits for `run` and `together`, and nothing typed could end them. A set of sleepers
could hold it for the whole sleep budget. ADR-287 also recorded that on aarch64 a byte typed during
a run made every `wfi` return at once.

## Decision

* **While a blocking run is on, a Ctrl-C the device offers belongs to the run.** The ring notes it
  and does not keep it, even when full. It is judged on the offered byte, so the cancel that ends a
  line which lost bytes is never taken for one. Every other byte is kept, in order, for the editor.
* **Every program not yet finished ends**, sleepers included, and is reported by name as
  `TERMINATED (interrupted by the operator)`. Its pages are given back the way any ended program's
  are. No death record is made: nothing faulted.
* **The run loop asks before every turn and every wait** (`jobs::next_awake`). aarch64 and riscv64
  read the UART there, because a run leaves its interrupt pending or masked. x86-64 reads COM1; its
  PS/2 keyboard arrives by interrupt. A held USB keyboard is polled on aarch64 and x86-64.
* **On aarch64 the UART interrupt taken from a program is drained.** It was answered like a timer
  tick: counted against the program's budget, with the line left asserted, so it fired again at once
  and `wfi` returned at once. That ADR-287 limit is gone.

## Evidence

* Host: a watched Ctrl-C is taken once and not kept, others are kept in order, a damaged line's
  cancel is not one, a full ring still hears it; a stopped run leaves the wait while every program
  sleeps and names only the unfinished.
* Boot suites on the three processors: two new invariants. A Ctrl-C between two other bytes, offered
  while a program's read is served, ends that program and a spinner, the two bytes remain, and every
  frame and heap byte comes back.
* By hand, not a gate: on the three processors under QEMU, `ve`, Ctrl-C, `r` typed over serial
  during `together spin spin spin spin` ended all four programs, and `ver` then ran at the prompt.

## What not

* **The boot suites offer the byte to the ring, not through a device.** The device reads, the
  aarch64 interrupt path and the keyboards are not covered by a gate.
* **Not the desktop's terminal window.** Its keys are queued by the input session, which the run
  loop does not read.
* **Typed ahead is not an interrupt.** A Ctrl-C that reaches the ring before the run starts, as in a
  pasted block, cancels a line at the console as before.
* **Only `run` and `together`.** A background job is ended with `kill`.
* **A program in a long namespace write is interrupted after it**, not during.
