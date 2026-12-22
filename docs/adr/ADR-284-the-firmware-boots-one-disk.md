# ADR-284: The firmware is told which disk to boot

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-INFER-002, REQ-DRV-005 (their x86-64 gates)
**Builds on:** ADR-262 (every end-to-end gate in one command).

## Context

Since the ADR-274 wave at the latest, an x86-64 boot in a gate has now and then printed only the firmware's
screen clears and died at the watchdog, 240 seconds later, with not one byte from the kernel. It was
recorded as a flake, reproduced on trees the wave had not touched, and rerun by hand.

## What it was

The smoke gate's machine was booted in a loop until it hung, and its memory dumped from the QEMU
monitor. The processor was running firmware, and the return addresses on its stack, matched to the
modules in memory, read: `BdsDxe`, `DxeCore`, `UefiPxeBcDxe`, `VirtioRngDxe`, `Metronome`. OVMF was
connecting every device before choosing one to boot; that starts its PXE network-boot client on
the gates' network cards; that asks the gates' virtio entropy device for random bytes; and
the entropy driver polls for the device's answer without a bound. The kernel's image was never
opened. Why the device's answer sometimes does not arrive, in QEMU 11.1 or in OVMF, was not pursued.

## Decision

Every x86-64 gate gives its boot disk `bootindex=0`, and so do the boots `release-vmware.sh` checks
a package with. OVMF then connects that disk and boots it; the
network-boot client is never started. The devices stay on the machine for the kernel to drive.

## Evidence

* The same machine, booted until the kernel's first line or a deadline, up to four at once on one
  workstation: without `bootindex`, 50 of 60 came up and 10 hung (in an earlier series about one in
  fourteen); with it, 300 of 300 came up.
* The kernel's first line comes 2.0 to 2.3 s after power-on instead of 3.1 to 3.3 s.

## What not

* **Not a fix in the kernel**, which never ran, nor in QEMU or OVMF.
* **Not the benchmark's machines.** `comparative-bench.sh` and `boot-profile.sh` attach no entropy
  device and keep the boot path their recorded figures were taken on.
* **Not every flake.** The package's boots have a network card and no entropy device, so this cause
  was not shown for them. Six failed runs' logs were read back and none of them was this: four had
  booted, one was a host test and one a missing QEMU package.
