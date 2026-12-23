# ADR-306: A USB mouse moves the pointer beside the USB keyboard

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-DRV-031 (new)
**Builds on:** ADR-253 (xHCI driver), ADR-290 (hot-plug), ADR-298 (one hub), ADR-083 and ADR-084
(the desktop's pointer).

## Context

The driver held one keyboard. A machine whose only pointer is a USB mouse had a desktop it could
not point at.

## Decision

* **One keyboard and one boot mouse, each on a root port or behind the held hub.** Four frame and
  slot banks, all allocated at bring-up: the device being enumerated, the hub, the keyboard, the
  mouse. A kept device swaps its bank out of the enumeration bank, so a later attach needs no new
  frame and no wider IOMMU grant.
* **The boot search still looks for a keyboard only.** The kept controller then looks at the other
  connected ports once, which is where the mouse is found. With a keyboard bound, a device that is
  not a mouse is passed over without a log line.
* **A mouse is asked for one packet.** Its report must carry at least 3 bytes (buttons, X, Y) and
  no more than one packet; a shorter one, or a residual larger than what was asked, costs the mouse
  and not the controller. Bytes after the third are not read.
* **The desktop's own pointer path.** A report becomes relative-axis, button and sync events.
  `PointerDecoder` learned relative movement, counted from where the cursor is and clamped to the
  scanout, so the tablet and the mouse share one cursor. Each button change ends its own batch.
  Leaving releases any held button.
* **A hub no longer waits for the keyboard to leave.** While the mouse is missing, a hub plugged in
  beside a bound root-port keyboard is set up at once (ADR-298 deferred it).
* **One decoder for two pointers.** A mouse sync that lands inside a half-delivered tablet batch
  commits or refuses that batch; the mouse's own events are delivered under one desktop borrow.
* **The VT-d isolation gate accepts "no table at all".** The driver's ten extra boot frames moved a
  later driver's frames into a 2 MiB region the first window's tree has no table for, and
  `vtd::leaf_present` refused the question instead of answering "no leaf". It now answers no;
  editing such a leaf stays refused.
* **No desktop, no pointer.** Without one the mouse's events are discarded.

## Evidence

* Host: `kernel-core/tests/xhci.rs` (keyboard and mouse together; both buttons changing at once;
  50 mouse unplug cycles with a button held and frames, DMA regions and slots unchanged; a short
  report; both behind the hub and lost with it) and `tests/vinput.rs` (relative movement and
  clamping, including extreme values).
* `scripts/usbkbd-e2e.sh`, desktop leg, x86-64 and aarch64 (behind SMMUv3), QEMU 11.1: a
  `usb-mouse` beside the keyboard moves the cursor by exactly what was moved, a click on empty
  space takes focus off the terminal and one on the terminal gives it back; the mouse is pulled, a
  hub and a mouse behind it are added, the same is done again, and the hub is pulled with it.

## What this is not

* Boot protocol only: two buttons, no wheel, no middle button, no acceleration or speed setting.
  A tablet-style absolute USB pointer (`usb-tablet`) has no boot protocol and is not driven.
* One keyboard and one mouse. A combined receiver that offers both on one device is taken as a
  keyboard only.
* A mouse that is the only device behind a hub the boot search let go is not seen until that hub's
  port changes.
* The pointer is polled by the console's loop, as the keyboard is, so it does not move while a
  command runs without that loop.
* The per-report path uses queues sized at bring-up; no `used_bytes()` measurement covers it.
* Only QEMU's `usb-mouse` was run. RISC-V has no xHCI driver.
