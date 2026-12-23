# ADR-307: A USB stick is a block device the operator may read

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-DRV-035 (new)
**Builds on:** ADR-024 (`BlockDevice`), ADR-253..256 and ADR-290 (xHCI, come and go), ADR-270
(the kept controller's SMMU window), ADR-298 (one hub tier), ADR-306 (a mouse beside the keyboard).

It follows ADR-223 and ADR-225 (no disk the machine was not given is written) and ADR-266 (a
command left with the device must not complete later: here the endpoint is stopped or the slot
disabled).

## Context

The xHCI driver drove keyboards, hubs and a mouse over control and interrupt endpoints. A storage
stick needs bulk endpoints, the Mass Storage Bulk-Only Transport and a few SCSI commands.

A stick is untrusted: anyone with the machine in reach can plug one in, and its controller can say
anything.

## Decision

* **The machine finds it, reports its size, and reads it when asked. Nothing more.** It is never
  formatted, never mounted, never the persistent or root disk, and nothing is read from it until
  the operator asks. The boot suite and the boot keyboard search read a healthy stick's
  descriptors, pass it over and say nothing else to it.
* **One verb, `usbdisk [BLOCK]`.** Alone it prints the vendor, product and size. With a block
  number (4096-byte blocks) it prints that block's first 64 bytes as hex: a stranger's bytes never
  reach the screen as text. The device's name strings are cut to printable ASCII. It needs the
  Inspect authority and is classified `Safe`: it changes nothing and nothing leaves the machine.
  So a plan may run `usbdisk N` unapproved, as it may `cat`: the planner then sees 64 bytes as
  hex, and the console waits at most the read's deadline.
* **No write path is reachable.** `write_block` and `flush` exist behind `BlockDevice`
  (`StickBlocks`) and are proved on the host. No verb and no kernel path calls them. A later
  writing verb must be `Destructive` and need the operator's word.
* **One stick, one more frame bank** and two frames (bulk-OUT ring, one block of data), all
  granted at bring-up, so the SMMU and VT-d windows cover them and no attach allocates.
* **Attach** happens in the console's polling loop, like a mouse: SET_CONFIGURATION, Configure
  Endpoint for the two bulk endpoints (SuperSpeed burst from the companion descriptor), INQUIRY,
  TEST UNIT READY (with REQUEST SENSE) until ready, READ CAPACITY(10). All of it shares one 5 s
  deadline. A device that is not a direct-access disk, has a block size other than 512 or 4096,
  has no whole 4096-byte block, or needs READ CAPACITY(16) is refused by name.
* **Every word is checked.** A Command Status Wrapper must be 13 bytes with the right signature
  and tag, a status of 0 or 1 and a residue no larger than the transfer. A read that moves less
  than a block is an error whatever the status says, and the data frame is cleared first. A
  transfer event must name the TRB and endpoint posted.
* **Failure is bounded and local.** Each read, write or flush has one 4 s deadline. A stall is
  cleared (Reset Endpoint, CLEAR_FEATURE, Set TR Dequeue Pointer). Any other transport failure is
  followed by reset recovery: both endpoints are stopped first, so no earlier transfer can
  complete later, then the class reset. Recovery has 2 s of its own. A stick that does not recover,
  or is unplugged, is let go and its slot disabled. The keyboard, mouse and hub are not touched.

## Evidence

* Host, `tests/xhci.rs`, the mock now with a disk: size, 400 reads across the ring wrap, write,
  flush and read back through `BlockDevice`; wrong signature, tag, residue, status and length;
  short data; a failed command with its sense key; stalls of each phase; a hang; data that arrives
  while the endpoint is stopped; a recovery that is refused; unplug mid-read and between reads 50
  times with equal frame and grant counts; eight probe refusals; behind a hub, pulled from it, and
  the hub going bad. After each failure the keyboard types and the mouse moves.
* Sabotage seen to fail, one at a time: each CSW check, the printable filter, the range check, the
  short-read check, the device-type, block-size and capacity checks, recovery, the endpoint stop before the class reset, both
  stall clears, the unplug paths, the early return of the port scan and the held-port guard.
* Live, `scripts/usbkbd-e2e.sh`, x86-64 and aarch64, first leg: a QEMU `usb-storage` beside the
  USB keyboard; size, the marker bytes of block 1, a block past the end, `device_del`,
  `device_add`, the keyboard typing throughout, and the image unchanged.

## What this is not

* Not proof against a broken device at boot. A device of any kind whose descriptors cannot be read,
  on a machine with no boot keyboard, fails the boot suite, as before this ADR.
* Not a filesystem, a mount or a boot source.
* WRITE(10) and SYNCHRONIZE CACHE are not run against QEMU or hardware: host proof only.
* LUN 0 only; GET MAX LUN is not asked. No UAS, no READ(16)/CAPACITY(16), one block per command.
* One stick. A second is ignored until the first leaves.
* A read blocks the console, keyboard included, until it ends or its deadline does.
* Not run on real hardware. RISC-V has no xHCI driver.
