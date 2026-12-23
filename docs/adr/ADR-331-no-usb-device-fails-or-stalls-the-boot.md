# ADR-331: No USB device fails or stalls the boot

**Status:** Accepted (2026-12-24)
**Requirements:** REQ-DRV-036 (new)
**Builds on:** ADR-228 (a driver skips what it does not drive), ADR-253 (the xHCI suite), ADR-298
(one hub tier), ADR-307 (a USB disk).

## Context

The xHCI boot suite mixed two things: invariants of this kernel's driver, whose failure stops the
boot, and what an unknown device answers. On a machine with no boot keyboard, one device whose
descriptors could not be read failed the suite, and so the boot. Anyone who could plug something in
could stop the machine. A silent device also cost 2 s per request, and a keyboard that typed while
the suite listened failed "an idle keyboard types nothing".

## Decision

* **A device's doing is a named refusal.** A timeout, stall, completion code, bad or
  self-contradictory descriptor, unplug or self-reset releases that device, is logged as
  `xhci: passed over, ...` (the first four) and the search goes on.
* **The controller's failure stays fatal**, as before. It is: bring-up refused (invariant 1); the
  DMA gate (2); an event naming a TRB or slot that is not the one awaited; no frame, or an address
  the controller cannot reach; a command ring that does not stop when aborted; Disable Slot
  failing; USBSTS halted, Host System Error or Host Controller Error after the search (all
  reported at invariant 3); and a controller that does not halt (7).
* **One allowance for the whole search.** `BOOT_SEARCH_BUDGET_NS` (5 s) ends every wait on a
  device, including the power delay a hub names, and no further port is tried after it.
  `BOOT_REQUEST_BUDGET_NS` (500 ms, USB 2.0 §9.2.6.4) bounds one request so that one silent device
  does not use it all. A command is the controller's work and is never cut by the allowance (a
  healthy command takes time on real hardware, and aborting it would leak its slot): it has 2 s,
  except Address Device, which waits on the device and has the request's 500 ms. So a search ends
  within the allowance, one request and the slots given back. An interactive boot searches twice
  (the suite, then keeping the controller).
* **What moved from fatal to refusal** includes every command completion code and an output context
  that does not show the promised state, since a device's numbers can cause both. A driver
  regression of that kind is now caught by the VM gates, which require all 7 xHCI invariants with a
  good keyboard attached.
* **A command left unanswered is aborted** (xHCI 1.2 §4.6.1.2). Before, the ring stayed blocked
  and the slot could not be disabled.
* **The keyboard's own words cannot fail the suite.** Invariant 6 is now "polling the keyboard
  raises no controller fault": what it sends is dropped, and a failed report is logged. The count
  stays 7, so a driver that stops finding a good keyboard still fails the VM gates.
* **A configuration naming endpoint 0 as its interrupt endpoint is refused**: configuring it would
  overwrite EP0's context.

## Evidence

* Host, `tests/xhci.rs`: the mock has devices that stall, stay silent, leave or reset themselves at
  each of port reset, Address Device, the 8-byte and whole device descriptor, the configuration head
  and whole, SET_CONFIGURATION, SET_PROTOCOL and Configure Endpoint; answer empty, short,
  oversized or contradictory descriptors; several before a good keyboard on root ports and behind
  the hub; twelve silent devices within the allowance; a controller that answers no command, and
  one that raises a host system error.
* The new tests run against the code before this ADR fail: the suite returns a failure at
  invariant 3, or at 6 for the typing keyboard.
* Command completions posted late, swept so that the deadline crosses a good keyboard's
  enumeration: no error and no slot left enabled.
* Live, `scripts/usbkbd-e2e.sh`, x86-64 and aarch64: a `usb-tablet` on a lower port than the
  keyboard; and, with no keyboard, a tablet and a hub with `usb-audio` and `usb-serial` behind it.
  All are passed over as not a keyboard (none fails enumeration), the console comes up and a
  keyboard plugged in later types.

## What this is not

* Host proof only for bad devices: the QEMU devices tried all enumerate cleanly, and the command
  abort has not run on QEMU or hardware.
* A slow real keyboard (a request over 500 ms) is passed over at boot with `Timeout`; the console's
  polling picks it up.
* A keyboard behind more than about nine silent devices may be missed at boot. The console's
  polling finds it afterwards.
* After boot the console's polling still waits up to 2 s per request (5 s for a disk probe) on a
  bad device, once per port change.
