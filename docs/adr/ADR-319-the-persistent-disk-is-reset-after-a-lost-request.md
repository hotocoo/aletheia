# ADR-319: The persistent virtio-blk disk is reset after a lost request

**Status:** Accepted (2026-12-23)

**Requirements:** REQ-DRV-034 (new)

**Builds on:** ADR-266 (a command left with the device wedges the driver), ADR-267/269 (virtio
devices recover by reset), ADR-260 (completion wait), ADR-318 (writes in flight).

## Context

A request left with the device wedged virtio-blk until reboot. `VirtioBlk::reset` existed, but
only the boot suites called it, and nothing above the driver can: the console sees a
`BlockDevice`.

## Decision

* **The driver triggers it**, at the moment it wedges (timeout, foreign or repeated used id), inside
  the failing call. The call still returns its error and nothing is retried. Off by default:
  `enable_recovery` is called only for the console's persistent disk, because the VT-d and SMMU
  suites wedge the scratch disk on purpose and read the faults it leaves.
* **The reset is the fence.** It writes status 0 and waits, at most 1 s, for it to read back
  (VIRTIO 1.1 4.1.4.3.2). The device has then ended its use of the frames (2.1), so nothing of the
  lost request can land after the call returns. The queue is rebuilt in the same frames, nothing is
  allocated, and the MSI-X binding is made again.
* **At most 3 times a boot** (`RECOVERY_LIMIT`). Each costs a whole completion budget first.
* **After a lost write or flush the disk is read-only until reboot.** The journal keeps no memory of
  a failed commit: the next commit would overwrite the slots and the record of one whose home writes
  may be half done. With no further write, the medium is what a power cut at that instant could have
  left, and `mount` replays or discards it as it does after one (ADR-024, ADR-183). After a lost read
  nothing is in doubt and writes go on.
* **Fail closed.** The driver stays wedged if status does not read back 0, FLUSH or the capacity
  changed, the queue shrank or the vector is refused.
* **A mount that fails with a device error formats nothing.** The console formatted on any mount
  error; with a disk that recovers, one lost read at mount would have wiped the namespace. The arm is
  in the three targets' `mount_or_format` and no host test reaches it.
* The x86-64 console restores the full completion budget, which the VT-d gate had shortened to
  0.5 s for its probes.

## Evidence

* Host, `tests/virtioblk.rs`: a lost read and a foreign id fail the call, leave the caller's buffer
  alone, and the disk reads and writes again with its interrupt bound again; a lost write, run write
  and flush leave it read-only, and no write rings the doorbell; recovery stops after 3; a status
  that never reads 0 and a vanished FLUSH feature leave it wedged.
* Live, `crash-e2e.sh`, all three CPUs: QMP throttles the disk's writes to 1 byte a second, a
  console `write` fails after the 20 s budget, the reset disk answers `cat`, refuses the next write,
  and after a reboot the object is one whole version and writes work.
@@MUT@@

## What this is not

* No journal replay without a reboot. That needs `fs.rs`/`storage.rs` to recover before the next
  commit; until then a lost write costs write access for the rest of the boot.
* Until that reboot, reads see the medium as it stands: a commit cut in its home writes can show a
  mixed directory and bitmap. The replay at mount repairs it.
* A device that answers with an error status is not reset. A later commit after such an error still
  overwrites the failed one's record, as before this ADR; this is not fixed here.
* Interrupt delivery after a reset is not proved live; the host test counts the rebind.
* Nothing tells the operator the disk went read-only.
* The mock is synchronous, so no host test holds a late completion. Live, QEMU's reset drains the
  throttled request before status reads 0, so the lost write may be on the medium; the gate accepts
  either version.
* Not live: a lost read, a lost completion on real silicon, the 3-times bound, and a reset that
  fails.
* NVMe and AHCI still wait for a reboot.
