# ADR-287: A waiting program sleeps

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-USER-018 (new)
**Builds on:** ADR-213 (background programs), ADR-222 (the clock), ADR-239 (weighted turns), ADR-180
(the console's idle loop), ADR-168 (the x86-64 PIT is stopped when idle).

## Context

A program could wait only by reading `SYS_CLOCK` in a loop. `snake` did it twice. A waiting program
spent its slices, a `run` of it spent its preemption budget waiting, and the console asked for
turns without ever halting while any program was left running.

## Decision

* **`SYS_SLEEP` = 17 takes nanoseconds** and needs no grant, like `SYS_CLOCK`: it only gives the
  processor up. It returns 0. A request longer than an hour (`MAX_SLEEP_NS`) is cut to an hour.
  The handler parks it; the run loop records a deadline on the program's slot.
* **No turn before the deadline.** `Jobs::next_turn` passes over sleepers. A blocking `run` or
  `together` takes a sleeper out of the priority scheduler (`suspend`, `resume`), so a sleeper the
  advisor ranks first cannot displace an awake program.
* **Time slept is not saved up.** A job's pass counts as no less than the pass of the last turn
  given, so a woken job takes turns from the present and a newcomer does not start in the past.
* **A blocking run is still bounded.** A sleep costs no preemption budget, so it has its own: a
  program that asks for more than 60 s in all (`RUN_SLEEP_BUDGET_NS`) is abandoned, as one that
  spends its slices is. Background jobs have no such bound; `kill`, `jobs`, `weight` and reclaim
  treat a sleeper like any job, and reclaim is still asked for while every job sleeps.
* **Waiting when every program of a blocking run sleeps.** aarch64 and riscv64 arm one timer slice
  and `wfi` with interrupts masked, then set the deadline again, which withdraws the tick so the
  next slice is whole. aarch64 spins if the timer's line is not enabled at the distributor. x86-64
  puts the plain tick handler back, `sti; hlt`, and reinstalls the preemption entry.
* **The console halts only where a periodic tick already runs:** a live desktop (all three) or a
  held USB keyboard (aarch64, x86-64). It then wakes at most one tick late: the desktop's refresh
  as the operator set it (ADR-219), or 10 ms for the USB keyboard. Without either it keeps asking
  for turns as before, because nothing would end the halt (on x86-64 the PIT is stopped). No timer
  code was added for the background case.
* **`snake` sleeps** its step and its crash pause. Input typed meanwhile waits in its window's
  queue, as before.

## Evidence

* Host: a sleeper gets no turn before its time and saves none up; a nap is cut to the maximum, does
  not wrap, and is counted against the run budget; a blocking run waits only when every program
  sleeps; the syscall number round-trips and needs no authority.
* Boot suites: three new invariants on each processor. `probe nap` is not given its turn back
  before its deadline; `probe sleepever`
  under `run` is abandoned after one slice; in the background one sleeper wakes and ends while one
  asleep for an hour is killed after its single slice, and every frame and heap byte comes back.
* `scripts/vm-e2e.sh`, `vm-e2e-riscv.sh`, `vm-e2e-x86.sh` pass (68, 68, 76 user-mode invariants).
  `console-e2e.sh` passes on the three processors and `desktop-e2e-dt.sh` on aarch64 and riscv64,
  where `snake`, sleeping between steps, takes its turn and ends with its score.
* A first x86-64 run failed the `sleepever` invariant, presumably because a tick ended the first
  slice before the call; the log was not kept. The boot checks now count the call apart from
  timer-ended slices.

## What not

* **The halt itself is not measured** and no invariant observes it: neither host CPU time nor the
  number of turns asked for while every job sleeps.
* **A console with no desktop and no USB keyboard still busy-polls** while a job is live.
* **A byte typed during a blocking run on aarch64 ends each `wfi` at once**, so that wait spins.
* **The console halt with a sleeper is not exercised on x86-64 or with a USB keyboard**; by
  reading only.
* **A blocking run is not interruptible.** `together` can hold the console for up to the sleep
  budget of its programs.
* **Sleep is not a timer or an event wait.** A sleeping program is not woken by input.
