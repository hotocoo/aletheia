# ADR-298: A USB keyboard may sit behind a hub

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-DRV-029 (new)
**Builds on:** ADR-253 (xHCI driver), ADR-255 and ADR-256 (the USB keyboard at the console),
ADR-290 (hot-plug).

## Context

ADR-290 named its limit: no hubs. A keyboard plugged into a desk hub, or into a monitor or a
docking station, was passed over as a device that is not a keyboard.

## Decision

* **A class 9 device on a root port is held as a hub.** The driver reads its configuration and hub
  descriptor, configures the status-change endpoint with the Slot Context's Hub bit and Number of
  Ports set, powers every port, waits the hub's power-good time and reads every port.
* **One tier, one hub, one keyboard.** A hub behind a hub is refused as `HubTier`, a second hub as
  `SecondHub` while the held one has a device on it, and a SuperSpeed hub or one with no port or more than 15 as `UnsupportedHub`. Each
  further tier would need its own slot and frames, so the five tiers of the specification are not
  free.
* **A hub never fails the boot.** One that stalls, goes silent or misdescribes itself is released
  (slot and endpoint; the frames are reused), named in the log and in the kept machine's first
  notice, and the search goes on over the root ports. Before hubs were driven such a machine
  booted, and it still does. A controller that answers wrongly still fails.
* **A hub without a keyboard does not hide one.** At boot the search lets a hub go for the next one
  whenever no keyboard was behind it; if the next one then fails, the last good one is set up
  again. A hub plugged in at run time takes the place of a held hub only when that hub is empty.
  Root ports known to hold a spare hub are not revisited when a keyboard leaves, so the hub it was
  behind stays.
* **Two frame banks.** A second set of five device frames is allocated at bring-up, so a hub and
  the keyboard behind it need no new frame and no wider IOMMU grant at run time. Once a device
  turns out to be a hub, the two banks swap, so the device bank is free for what is behind it.
* **Addressing behind the hub.** The route string is the hub port, the Root Hub Port Number is the
  hub's, and a low- or full-speed device behind a high-speed hub is given the hub's slot and port
  as its transaction translator. Think time is copied from a high-speed hub's descriptor only.
  Only the single-TT alternate setting is used.
* **The status-change bitmap only means "look".** As with a root port event, every port's status is
  read, so the bitmap is never used as an index. Port changes are cleared and debounced like root
  port changes, and at most one device is enumerated per poll.
* **One interrupt completion is kept per endpoint.** A keystroke can now complete while the hub is
  being asked something, and a hub change while a command is in flight. Such a completion is held
  and handled on the next poll instead of being refused or dropped.
* **Losing the hub frees everything below it first.** The keyboard's keys are released, its slot is
  disabled, then the hub's. A hub that answers wrongly is dropped the same way and is not tried
  again until its root port changes. A controller that answers wrongly is halted as before.

## Evidence

* Host (`kernel-core/tests/xhci.rs`, 32 tests, 11 new, against a simulated controller with a
  simulated four-port hub): a keyboard found behind a hub at boot, with the Slot Context words
  compared with literals from xHCI 6.2.2; TT fields for a low-speed keyboard behind a high-speed
  hub and none for a high-speed one; 100 keyboard unplug cycles and 100 hub unplug cycles with
  frames allocated, DMA regions and enabled slots unchanged; a keystroke completing during a hub
  request; hubs that report 0, 16 or 255 ports, a wrong descriptor length or type, a short status
  word, or SuperSpeed; hubs that stall, go silent or lie, alone and with a keyboard on a later root
  port, with slots and frames counted; an empty hub ahead of the keyboard's; a second hub refused
  while the first is in use; a hub that turns bad with a keyboard behind it; a port that never resets; a hub behind the hub.
* `scripts/usbkbd-e2e.sh`, x86-64 and aarch64 (the latter behind SMMUv3), QEMU 11.1 on an Apple
  host under load: a hub leg per machine boots with the keyboard behind a `usb-hub`, types, pulls
  the keyboard from its hub port and puts one back, then three times pulls the hub with the
  keyboard on it and puts both back, typing after each, and last puts a hub behind the hub, which
  is refused by name while the first hub goes on working. All pass, with the older legs.
* **Negative controls, host simulation.** Each change to the driver
  fails at least one test: no route string (boot find, keystroke during a hub request, cycles,
  high-speed translator); no Hub bit (both Slot Context tests); no TT fields, and no think time
  (the high-speed translator test); no held completions (the keystroke during a hub request); no
  port bound (the lying hub); a dropped hub keeping its keyboard, or being retried (the hub that
  turns bad).
* **Negative controls, booted x86-64 image.** With the route string off by one the hub leg fails:
  nothing behind the hub is found or bound. With the Hub bit left out the hub leg still passes, so
  QEMU does not check it.

## What this is not

* One hub tier and one hub held. At run time a second hub is refused while anything, keyboard or
  not, is on the held one. A keyboard plugged later into a hub that was let go is not seen until
  that hub's root port changes or the held hub is unplugged. A hub plugged in while a root port
  keyboard is bound is set up only after that keyboard leaves.
* The boot suite now sets up every USB 2 hub it meets. A silent hub holds the boot for one wait
  budget (2 s) per request left unanswered before it is passed over, and only QEMU's hub was run.
* QEMU does not notice a missing Hub bit, and Number of Ports was not tried there, so those rest on the host
  simulation alone.
* QEMU's `usb-hub` is a full-speed USB 1.1 hub. High-speed hubs, transaction translators, think
  time and split transfers were run against the host simulation only, which was written from the
  same reading of the specification as the driver.
* A multi-TT hub is driven in its single-TT setting. No SuperSpeed hubs.
* Over-current is cleared and not otherwise acted on. A hub's own power source is not checked, so
  an unpowered hub that cannot feed a keyboard is reported only as a port that does not enumerate.
* Setting a hub up holds the console for its power-good time (at most 510 ms) and every port's
  status reads.
* Nothing was run on real hardware. RISC-V has no xHCI driver.
