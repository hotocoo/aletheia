# ADR-285: An idle core halts

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-INFER-010, REQ-SMP-002
**Builds on:** ADR-283 (every processor works on the model), ADR-045 (interrupt-driven console),
ADR-264 (NVMe and AHCI completions by interrupt).

## Context

ADR-283 moved aarch64's SMP suite in front of its device suites and left the started cores waiting
in `WFE`, woken by `SEV`. Every local gate passed. On the CI runner all three aarch64 boots stopped
at NVMe invariant 30: a completion was picked up by the bounding timer and not by its interrupt.

The runner's QEMU is 10.2.1; the workstation's is 11.1. On 11.1 an A-profile `WFE` halts the
emulated core. With `WFE` replaced by `YIELD`, which never halts, the same gate cost 157 s of host
processor time instead of 44 s over the same 43 s of wall time: three idle cores each kept a host
core busy. That QEMU 10 behaves this way was inferred from this and from the failure, not measured on
10.2.1; the failure itself did not reproduce on the 16-core workstation, loaded or not. RISC-V and
x86-64 already waited in `WFI` and `HLT`.

## Decision

* **An idle aarch64 core waits in `WFI` and is woken by an SGI**, as RISC-V's is by an SBI
  interrupt. Interrupts stay masked on it: a pending one ends the wait without being taken, and the
  core acknowledges it at its own GIC interface. One sent between the look and the sleep is pending
  and ends the sleep at once.
* **The distributor stays on once the SMP suite has run**, because it is what delivers the wake.
  The user-mode run now takes down only its own core's interface, and asks that interface, not the
  distributor, whether the console already owns the interrupt path.

## Evidence

* `scripts/vm-e2e.sh`: PASS, 47 s of host processor time (44 s with 11.1's halting `WFE`, 157 s with
  a yielding one). SMP, NVMe, AHCI and the crew's invariants hold.
* `scripts/infer-e2e.sh`: 13 legs PASS, four processors on every machine and parts done by the
  others, so the SGI does wake them.
* The CI run of this commit is the test of the claim; the previous run's three aarch64 failures were
  this.

## What not

* **Not a power measurement**, and nothing about real hardware, where `WFE` halts too.
* **Not a guard against the next one.** No gate runs an older QEMU locally; CI does.
