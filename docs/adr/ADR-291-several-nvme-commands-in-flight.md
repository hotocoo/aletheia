# ADR-291: Several NVMe commands in flight

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-DRV-026 (new)
**Builds on:** ADR-223 (NVMe), ADR-248 (a run of blocks), ADR-252 (several virtio-blk requests in
flight), ADR-264 (completions wake the CPU), ADR-266 (a command left with the device wedges the
driver).

## Context

virtio-blk carries a run of blocks in a few requests behind one doorbell (ADR-248, ADR-252). NVMe,
the driver for a device class real machines ship, still moved one 4 KiB block per command and
waited for it: a 48-block read was 48 round trips.

## Decision

* **`read_run` sends multi-block commands.** A command carries at most 8 blocks
  (`NVME_RUN_BLOCKS`), fewer if the controller's MDTS says so. At most 4 (`NVME_IN_FLIGHT`) are
  posted behind one doorbell, fewer if the queue is smaller (a queue of `depth` entries holds
  `depth - 1`).
* **PRPs over the driver's own frames.** Each of the 4 slots owns 8 data frames. PRP1 is the first;
  PRP2 is 0 for one page, the second frame for two, else a list of the remaining frames. The four
  lists share one frame. All 33 frames are allocated once at init and registered with the DMA gate,
  which checks every address before any entry is written.
* **One engine for one or several commands.** A single command is a batch of one, so admin, single
  reads, writes, flush and runs validate completions the same way: by command id in any order, each
  consumed slot acknowledged and the phase flipped at the wrap, one clock budget for the batch, the
  platform wait entered before each look (ADR-264). One interrupt may cover several completions.
* **No DMA into reused memory.** A command only ever names the driver's frames, which are never
  freed or lent; the caller gets a copy, and only after every command of its batch succeeded. An
  error status is remembered and the rest of the batch is still reaped, so nothing stays with the
  controller. Silence, a foreign id, a repeated id (`DuplicateCompletion`) or a wrong queue wedges
  the driver (ADR-266): nothing touches those frames again until `reset` has disabled the
  controller, which ends its commands.
* **Writes are unchanged.** The `BlockDevice` seam has no run write, the journal writes single
  blocks by design, and crash ordering is not touched.

## Evidence

* Boot, x86-64 and aarch64: NVMe family 31 to 33. Write group: 48 blocks that all differ, read as
  runs of 1, 2, 3, 7, 8, 9, 17, 33, 47 and 48 (one, two and list PRPs, short and full batches,
  more commands than the 16-entry queue), each block compared with its own bytes. Interrupt group:
  a 48-block run completes through the wait with none polled and no bound wake. Reversing the PRP
  list order fails the boot at invariant 9.
* Host (`kernel-core/tests/nvme.rs`, 28 tests): the simulated controller now walks PRPs from the
  specification and enforces MDTS. New: doorbells and pages per command for a run; queue wrap;
  reverse-order completions; MDTS 1, 2 and none, MQES 1 and 2; an error on one command (run fails,
  nothing of the batch handed back, not wedged); a lost, foreign and repeated completion (wedged,
  no further doorbell, reset recovers); a deferred controller with the platform wait.
* Timed and reported (not gated), 48 blocks, one command per block (the behaviour before this ADR)
  / runs of 8 one at a time / 4 runs in flight, QEMU 11.1 TCG, polled, three boots each:

  | CPU | per block | runs, 1 in flight | runs, 4 in flight | load |
  |---|---|---|---|---|
  | aarch64 | 2866 us | 1038 us | 271 us | 45 to 51 |
  | aarch64 | 1053 us | 294 us | 181 us | ~9 |
  | aarch64 | 1581 us | 322 us | 202 us | ~10 |
  | x86-64 | 5057 us | 904 us | 535 us | 38 to 51 |
  | x86-64 | 1143 us | 329 us | 202 us | ~9 |
  | x86-64 | 2115 us | 345 us | 248 us | ~10 |

  At load 9-10 a run in flight is 5-8.5x over one command per block, and 1.4-1.7x over runs one at
  a time. The host was never idle; the loaded first boots are listed, not relied on.
* More than 14.9 MB of heap stays free after every suite on both targets. The driver takes 33 more
  4 KiB frames, once.
* Gates: `vm-e2e.sh`, `vm-e2e-x86.sh`, `conformance.sh`, `infer-e2e.sh`, `crash-e2e.sh`, the
  kernel-core tests and clippy, and `check-{boundary-docs,traceability,threat-model,register,ci-parity}.sh`
  pass.

## What this is not

* One I/O queue pair and one caller. Nothing queues independent requests from different callers.
* Reads only. AHCI still moves one request at a time.
* A batch is waited for whole; the next is not posted while the first drains.
* The refusals are proved against the hosted simulated controller only. QEMU's controller does not
  lose, repeat or reorder completions on request.
* No NVMe function has an IOMMU window on VT-d or SMMUv3: the driver is opened for its boot suite
  and disabled when dropped, before either IOMMU suite turns translation on. The frames are in the
  driver's grant list, but NVMe under translation was not run.
* RISC-V runs no NVMe. QEMU's model, not silicon; the times are an emulator's.
