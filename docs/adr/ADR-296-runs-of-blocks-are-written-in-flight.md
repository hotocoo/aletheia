# ADR-296: Runs of blocks are written with several commands in flight

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-DRV-027 (new)
**Builds on:** ADR-024 (the journal), ADR-062 (fault injection), ADR-232 (block cache), ADR-266
(wedged driver), ADR-291 (commands in flight).

## Context

ADR-291 gave NVMe runs for reads only. A journal commit writes its payload slots and then its home
blocks one command at a time, and each command waits for the one before it, although the protocol
needs no order inside either group.

## Decision

* **`BlockDevice::write_run` has no order.** The blocks of a run may land in any order, and after an
  error or a crash any subset of them may be on the medium. The default writes them one by one and
  stops at the first failure, so a device that does not override it behaves as before.
* **The journal uses it in three places, and its flushes do not move.** The payload slots are one
  run: the checksum in the record covers all of them, and the record is written only after the flush
  that follows. The home writes of a commit and of a replay are runs over each stretch of
  consecutive indices: the record is durable by then and recovery rewrites every one. The commit
  record stays a single `write_block` between two flushes. A block named twice is never twice in one
  run, so its two writes keep their order.
* **Replay validates every home index before it writes any.**
* **NVMe sends the run like a read run (ADR-291):** the same slots, frames, PRPs and batch engine.
  The bytes are copied into the driver's own frames before the doorbell. A batch is answered whole
  before the next is posted and before the caller can flush. A failed batch posts nothing further.
  A controller without the scratch serial is refused.
* **The cache** drops every cached copy of a failed run and updates them after a successful one.
* **The device guard** checks write authority once for the run.
* **The fault injector** consumes one write op per block of a run. `WriteFail` ends the run there;
  the new `WriteTear` refuses one block and still attempts the rest.

## Evidence

* Host, `tests/storage.rs`: for every flush-delimited stretch of a commit, every subset of its
  writes on top of what was flushed before (with an earlier committed record on the device) recovers
  to the whole old or whole new state.
* Host, `tests/nvme.rs`: commands and doorbells of a run write under MDTS and queue bounds with
  reversed completions; an error on one command of a batch leaves a subset that is not a prefix and
  posts no further batch; a lost completion wedges; an unmarked controller gets no command; a journal
  commit with each NVMe command failed in turn recovers whole.
* Host, `tests/faults.rs` and `tests/bcache.rs`: a torn payload run and a torn home run; a failed run
  leaves no stale cached block.
* Boot, x86-64 and aarch64: the run invariant now also writes 48 blocks as one run, reads each back
  alone, and refuses a run off the namespace. The family stays at 33.
* Sabotage seen to fail: payload left out of the record checksum; the flush between record and home writes removed; the cache
  keeping copies of a failed run; NVMe run frames filled in reverse; a batch error ignored. Removing
  only the flush between payload and record was not caught, and cannot be by this model: the record
  checksum already rejects a record whose payload did not all land. The flush stays.
* Timed and reported (not gated), 48 blocks: one command per block / runs of 8 one at a time / 4 runs
  in flight:

  | CPU | per block | runs, 1 in flight | runs, 4 in flight | load (1 min) |
  |---|---|---|---|---|
  | aarch64 | 1628 us | 277 us | 172 us | 15 to 23 |
  | x86-64 | 1246 us | 223 us | 169 us | 12 to 13 |

  QEMU TCG, polled, one boot per CPU, on a host shared with other builds: the gain over one command
  per block is 7x to 9x, and over runs one at a time 1.3x to 1.6x.
* Host, `tests/device.rs`: a run write without write authority is denied and changes nothing.
* Gates: `vm-e2e.sh`, `vm-e2e-x86.sh`, `vm-e2e-riscv.sh`, `crash-e2e.sh`, the kernel-core tests and
  clippy, and the `check-*.sh` scripts pass. `conformance.sh` was not run.

## What this is not

* The subset proof drops whole blocks. A block torn inside itself is covered only by the record
  checksum, as before.
* The torn-run proofs run against hosted devices. No gate cuts power under NVMe: `crash-e2e.sh`
  kills a machine whose namespace is on virtio-blk, which keeps the default one-by-one run write.
* virtio-blk and AHCI do not override `write_run`.
* The refusals are proved against the hosted simulated controller only. RISC-V runs no NVMe. The
  times are an emulator's, and the namespace a journal uses at boot is small.
