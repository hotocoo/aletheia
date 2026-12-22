# ADR-290: A USB keyboard may come and go

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-DRV-025 (new)
**Builds on:** ADR-253 (xHCI driver), ADR-255 and ADR-256 (the USB keyboard at the console),
ADR-228 (a driver leaves a machine quiet), ADR-270 (the kept controller's SMMU window),
ADR-080 (no device draining in hard-IRQ time), ADR-168 (a waiting console costs nothing).

## Context

ADR-255 named its limits: one keyboard, found at boot, and a live desktop that did not read it. A
machine that booted without a keyboard halted the controller, so nothing plugged in later was ever
seen.

## Decision

* **The controller is kept whether or not a keyboard is there.** `pci::xhci_keep` drops it only
  when it does not come up. No keyboard, or one that refuses at boot, leaves it running.
* **One set of device frames, allocated at bring-up.** Input context, output context, EP0 ring,
  interrupt ring and buffer are registered in `Xhci::init` and zeroed for each device after its
  predecessor's slot is disabled. A late attach needs no new frame, no heap and no wider VT-d or
  SMMU grant.
* **A port event only means "look".** A Port Status Change event sets a flag, and the next poll
  reads every port's PORTSC. The port number in the event is never used. A bound port that is not
  both connected and enabled is a detach, which also covers a device pulled out and put back
  between two polls.
* **Debounce, then one enumeration per poll.** A port must be quiet for 100 ms (`DEBOUNCE_NS`, USB
  2.0 7.1.7.3). A port that never settles is never enumerated.
* **Every wait stays bounded.** A transfer wait ends when its port loses the connection, any wait
  ends at the existing 2 s budget, and a flood of events cannot extend it. A device that fails is
  given up on by port, stage and error, and its slot is disabled. A controller that answers wrongly,
  or cannot disable a slot, is halted as before.
* **Detach releases held keys** (an all-zero report through the same difference), disables the slot
  and looks again at the other connected ports, where a second keyboard may have been waiting.
* **A live desktop takes the key events.** `BootKeyboard::events` yields what the virtio keyboard
  would have sent, and `Desktop::key_event` (the body of the pump's keyboard loop) routes them, so
  shortcuts and focus behave the same. With no desktop they are decoded into console bytes as
  before. No key translation is duplicated.

## Evidence

* Host (`kernel-core/tests/xhci.rs`, 21 tests, the new ones against the simulated controller):
  attach after start; detach with a report in the ring (keys released); pulled out after each of six
  control transfers and at Enable Slot, Address Device and Configure Endpoint; 100 attach/detach
  cycles with frames allocated, DMA regions and enabled slots unchanged; 500 plug/unplug flips with
  no command issued; a second keyboard taken when the first leaves.
* `scripts/usbkbd-e2e.sh`, x86-64 and aarch64 (the latter behind SMMUv3, so a late attach ran inside the window
  granted at boot), QEMU 11.1
  on an Apple host under load. Three boots each: keyboard at boot; controller only (on x86-64 with
  `i8042=off`, so no other keyboard exists); live desktop beside a virtio keyboard. Each does
  `device_del` and `device_add` over QMP and types on the added keyboard, on other root ports. The
  desktop leg checks that Alt+Tab from the USB keyboard takes focus off the terminal and brings it
  back, and the added keyboards type at the desktop too. All pass.
* **Negative control:** with the desktop's `key_event` call removed from both targets' `usbkbd::getc`,
  "USB keys reach the terminal window" fails on x86-64 and aarch64. On aarch64 it passed at first:
  the script named the display after the keyboard that binds to it, so the keys went to the virtio
  keyboard. The script now creates the display first.

## What this is not

* One keyboard at a time, and no hubs.
* Not interrupt-driven. A kept controller now ticks the console at 100 Hz even with no keyboard
  (ADR-168's idle cost, measured in ADR-255 at 0.75 % with a keyboard; not measured without one).
* The USB keyboard is read when the console asks for input. While a command or a foreground program
  holds the console, a desktop does not receive its keys, unlike the virtio keyboard's.
* Enumeration runs in the foreground and can hold the console for the wait budget per step on a
  device that stops answering.
* A device that stays connected after failing is not retried until its port changes.
* No x86-64 leg has a VT-d unit, so a late attach under VT-d was not run.
* RISC-V has no xHCI driver. Nothing was run on real hardware or on QEMU 10.2.
