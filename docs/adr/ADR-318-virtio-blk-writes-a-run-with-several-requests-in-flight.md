# ADR-318: virtio-blk writes a run of blocks with several requests in flight

**Status:** Accepted (2026-12-23)

**Requirements:** REQ-DRV-033 (new)

**Builds on:** ADR-252 (virtio-blk reads in flight), ADR-296 (a run write has no order), ADR-266 (a
command left with the device wedges the driver).

## Context

NVMe (ADR-296) and AHCI (ADR-302) override `BlockDevice::write_run`. virtio-blk, the disk every
persistent namespace uses under QEMU, took the one-by-one default, although it already kept four
read requests behind one doorbell.

## Decision

* **`VirtioBlk::write_run` uses the read run's slots, frames and batch engine** (ADR-252): up to 4
  `VIRTIO_BLK_T_OUT` requests of up to 6 blocks behind one doorbell, fewer on a small queue. The
  data descriptors are device-readable and the expected used length is 1.
* **ADR-296's contract is unchanged.** The whole run is range-checked before any request. The bytes
  are copied into the driver's frames before the doorbell. A batch is answered whole before the next
  is posted. A failed batch posts nothing further. No flush moves.
* **The batch checks are the read's.** A status other than OK fails the run after the batch is
  drained. A used id that is not a posted head, a repeated id and a lost completion wedge the driver.

## Evidence

* Host, `tests/virtioblk.rs`: one doorbell per batch, completions in either order, a queue of 8; a
  refusal before any request for a run off the device; an IOERR on one request leaving a subset that
  is not a prefix and posting no second batch; a wrong id, a repeated id and a lost completion each
  wedging the driver, which then rings nothing. The mock now refuses a data descriptor whose
  direction does not match the request type.
* Seen to fail: write data marked device-writable; no copy into the frames; batch error ignored; no
  range check; no batch offset.
* Boot, all three targets: the "runs in flight" invariant now also writes its blocks as one run, reads
  each back alone and refuses a run off the device. The family stays at 25.
* Gates: `vm-e2e.sh`, `vm-e2e-riscv.sh`, `vm-e2e-x86.sh` and `crash-e2e.sh` (12 rounds on each of
  the three CPUs) pass.
* Timed and reported (not gated), 48 blocks. One request per block is what `write_run` did before;
  "4 in flight" is what it does now:

| CPU | one request per block | runs of 6, 1 in flight | runs of 6, 4 in flight |
|---|---|---|---|
| aarch64 | 4770 us | 344 us | 278 us |
| riscv64 | 1926 us | 486 us | 201 us |
| x86-64 | 2588 us | 813 us | 298 us |

  One boot per CPU, QEMU TCG, polled, scratch disk, on a host shared with other builds (1-minute
  load 50 to 70).

## What this is not

* The faults are proved against the hosted mock only. No boot fails a queued write.
* `crash-e2e.sh` now kills the machine while this path writes the namespace, but it does not aim the
  kill inside a batch.
* The boot invariant compares bytes, so it would also pass on the one-by-one path; only the timing
  line shows that the disk queued.
* QEMU's model, not silicon. An emulator's times.
