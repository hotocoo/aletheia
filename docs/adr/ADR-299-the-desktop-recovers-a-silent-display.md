# ADR-299: The live desktop recovers a display that stops answering

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-GFX-019 (new)
**Builds on:** ADR-269 (the GPU driver wedges on an unanswered command), ADR-197 (the desktop sends
only what changed), ADR-196 (mode switch).

## Context

ADR-269 made the virtio-gpu driver refuse every command after one is never answered, and left the
live desktop out: nothing outside the boot suite reset the device, and the desktop ignored the
refusal, so one silent command left the screen dark until reboot.

## Decision

* **The pump asks on every tick.** `VirtioGpu::recover_tick(scanout, rid)` runs last in
  `Desktop::pump`, after input and drawing. A healthy device costs one clock read.
* **What an attempt does.** Reset and renegotiate as `VirtioGpu::reset` does, but keep the resource
  table: create each resource again, attach the same backing runs (kept in the table; their DMA
  registrations stay as they are), bind the scanout, then transfer and flush the whole resource.
  Nothing is allocated.
* **The desktop keeps composing while the display is down.** Only the device commands are skipped, so
  the backing holds the present picture and the recovery's full transfer is the repaint.
* **Bounded cost.** The pump runs with interrupts off on all three CPUs. Every command of an attempt
  has a budget of `RECOVERY_BUDGET_NS` (100 ms). A silent device costs one budget, because the first
  unanswered command ends the attempt; a device that answers each command just inside the budget
  costs five (with the desktop's one resource), 500 ms, plus the reset's register writes. The budget
  is read from `now_ns`, a free-running counter on all three CPUs (CNTVCT, `rdtime`, HPET or TSC), so
  it expires with interrupts off. The first attempt waits
  `RECOVERY_BACKOFF_FIRST_NS` (1 s), and the wait doubles to `RECOVERY_BACKOFF_MAX_NS` (30 s).
* **Probation.** A recovered device keeps the short budget for every command, and the back-off keeps
  its value, until it has stayed up for `RECOVERY_SETTLE_NS` (30 s). A device that answers the
  recovery and stalls on the next frame therefore costs 100 ms per cycle, not 5 s.
* **Read-out.** `input` prints `display: up|down, N recoveries`.
* **Mode switch.** `resolution` is refused while the display is down. If the device goes silent during
  the switch's own teardown, `into_devices` resets it, and a reset that succeeds revokes the DMA
  registrations before the pages are freed.
* **An unanswered attach revokes its registrations.** Before, the handles were dropped and stayed live.

## Evidence

* `kernel-core/tests/virtiogpu_recover.rs`, against a simulated device that forgets its resources,
  backing and scanout on reset: silence at each frame command and then at each of the five recovery
  commands; ten minutes and then fifty more attempts against a dead device with zero bytes allocated,
  DMA regions unchanged and the back-off spacing measured; probation; the attach revocation. The backing is
  two runs. Each of these seven defects was put in on purpose and failed a test: no re-attach, only
  the first run re-attached, an allocation per attempt, no revocation, no doubling, no probation
  budget, no transfer.
* Boot invariant 14 of the GPU suite also rebuilds a resource with backing on the real device. Its
  name and the count are unchanged.
* `Desktop::recovery_check`, on all three CPUs, on the desktop the boot has just installed: the wedge
  is forced and `pump` driven; the display reads down; a key reaches the terminal and a terminal
  write lands; no frame command is sent or tried; the next pump sends exactly the five recovery
  commands and reports one recovery. `vm-e2e.sh`, `vm-e2e-riscv.sh` and `smoke-test.sh` require its
  line. It skips the back-off, so it adds one attempt to the boot (up to three on a stalled host) and no wait, and it clears the
  outage record afterwards. On riscv64, removing `recover_tick` from `pump` failed it, and so did
  removing the skip in `show_frame`.
* `vinput-e2e.sh` asserts `display: up, 0 recoveries` on a live, pumping desktop.
* Gates: `vm-e2e.sh`, `vm-e2e-riscv.sh`, `vm-e2e-x86.sh`, `vinput-e2e.sh`, `desktop-e2e-dt.sh`. The
  rebuild half of invariant 14 was not mutated.

## What this is not

* **A device slower than 100 ms per command is not recovered**, and on probation a frame command has
  that budget too: a badly starved host can look like a dead device.
* **The first silence still costs 5 s** with interrupts off: the normal command budget is unchanged.
  Input arriving in that time waits in the device queues.
* **Silence is noticed only when something is drawn.** An idle desktop learns of it at its next frame.
* **No gate makes a device go silent.** QEMU always answers, so both boot checks force the wedge by
  setting the flag; real silence is proved only against the simulated device.
* **The mode switch refusal has no test.**
* **A device that answers with errors, without going silent, is not recovered** outside a recovery
  attempt.
* Only the desktop's scanout is restored, and the cursor is part of the composed frame.
