# ADR-328: A run a person is using is not ended by a budget

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-USER-026 (new)
**Builds on:** ADR-201 (slice budget), ADR-204 (return cap), ADR-287 (sleep budget), ADR-293 and
ADR-303 (Ctrl-C ends a blocking run).

## Context

A blocking run gave a program up after 64 timer-ended slices, 65536 returns to the kernel or 60 s
of sleep. `run edit` lost its unsaved text to them and `run echod` ended after 60 s idle. All three
date from before the operator could end a run.

## Decision

* **A program of a blocking run that has slept, on the live console, has no budget.** Sleeping,
  `SYS_SLEEP` or a network wait, is how a program shows it waits on someone. The operator ends it.
* **A program that never sleeps keeps all three budgets**, live console or not. It is a runaway.
* **A run whose operator was not told "Ctrl-C ends it" is bounded as before**: the boot suites, and
  any run before the console's input interrupt is armed.
* One function decides, `jobs::Nap::abandoned`; the targets hand it their slice and return verdict.
* The counters of a run now saturate: an unbounded run could otherwise overflow them.

## Evidence

* Host: a program that never slept is given up on either console; one that slept is kept only on
  the attended one.
* `scripts/desktop-e2e-dt.sh`, aarch64 and riscv64: `run edit memo2` is typed into, left idle past
  80 s of the guest's own clock, typed into again, saved and quit; `cat` shows all the text.
* `scripts/console-e2e.sh` is unchanged and still holds: `run spin` is abandoned at its slices and
  Ctrl-C ends four spinners. The boot suites are unchanged.

## What this is not

* **The kernel cannot tell a person from a script or a model on the serial line.** A model-driven
  console's `run` of a program that sleeps lasts until someone sends Ctrl-C or the program ends.
* **A program that sleeps once and then spins** is the operator's to end too.
* **A program that waits for nothing but computes for long** before its first sleep is still cut at
  64 slices, however slow the host.
* **In a program's own window Ctrl-C is the program's key** (ADR-303). Click the terminal window
  first, close the window (a program that ignores that stays), or use the serial line.
* **Background jobs get no turns and memory reclaim is not asked while a run holds the console**,
  now for as long as the operator lets it.
* **The DHCP lease is not renewed while a run holds the console** (the idle pass does it,
  ADR-321), so a long `run echod` can outlive its lease.
* **An idle `run echod` past 60 s is not proved live**, and the return cap is not reached by any
  live gate. Both follow from the same function.
* **x86-64 has no live editor step.**
