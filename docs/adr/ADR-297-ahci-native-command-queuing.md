# ADR-297: AHCI reads a run of blocks with several commands in flight

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-DRV-028 (new)
**Builds on:** ADR-225 (AHCI), ADR-248 (a run of blocks), ADR-264 (completions wake the CPU),
ADR-266 (a command left with the device wedges the driver), ADR-291 (the same for NVMe).

## Context

AHCI moved one 4 KiB block per command and waited for it. SATA has Native Command Queuing: the
host posts several commands and the disk completes them in any order.

## Decision

* **NCQ only when both ends say so:** `CAP.SNCQ` and IDENTIFY word 76 bit 8. The depth is the
  smallest of `AHCI_IN_FLIGHT` (4), the HBA's slots (`CAP.NCS`) and the disk's queue (word 75).
  Without NCQ, `read_run` is the one-command-per-block path as before.
* **`read_run` sends READ FPDMA QUEUED** of at most `AHCI_RUN_BLOCKS` (8) blocks each, up to the
  depth behind one `PxSACT` then `PxCI` write. Each slot has its own command table and 8 data
  frames, one PRD entry per frame, all registered with the DMA gate and allocated once at open.
* **Completion** is `PxSACT` empty of the issued bits and a Set Device Bits FIS received
  (`PxIS.SDBS`), in any order. PRDBC is not relied on. A `PxSACT` or FIS bit that was never issued is a violation.
  The driver acknowledges `PxIS`, then `IS`, before each look and once more after the last.
* **Never mixed.** A run returns only when its batch is complete, or with the port wedged, so a
  queued and a non-queued command are never outstanding together.
* **Errors (AHCI 1.3.1 §6.2.2.2).** Every command of the batch fails and the caller gets no byte
  of it. The port is stopped and recovered with a COMRESET, not by reading the NCQ error log: a
  COMRESET also covers a disk that answers nothing. A reported error resets at once; a lost
  completion or a foreign tag leaves the port wedged (ADR-266) until `reset`, which then does the
  COMRESET, so no late DMA lands in a reused frame.
* **Writes are unchanged**, including the scratch-serial rule. This lane adds no queued write.

## Evidence

* Boot, x86-64 and aarch64: AHCI family 32 to 34. Write group: 48 blocks that all differ, read as
  runs of 1, 9 and 48. Interrupt group: a run completes through the wait with none polled, both
  status registers read clear, and its bytes match block-by-block reads.
* Host (`kernel-core/tests/ahci.rs`, 25 tests): the simulated HBA has `PxSACT`, per-slot headers,
  PRD lists, Set Device Bits FISes, and a disk that after an NCQ error answers nothing until a
  COMRESET. It asserts on every `PxCI` write that queued and non-queued commands never overlap.
  New: completion in order and reverse; negotiation and both depth limits; lost completion; error
  in the middle of a batch; a tag never issued; one sleep per completion, and completions landing
  between the last acknowledgement and the `PxSACT` read; refused arguments.
* Mutations, each made to fail a host test: no final acknowledgement, no `PxSACT` write, no
  foreign-tag check, errors ignored, no COMRESET, no wedge, done at the first FIS, each of the
  four capability limits ignored, bytes copied before success, wrong frame order, no `PxIE` bit 3.
* Timed and reported (not gated), 48 blocks from block 0, one command per block / queued with 1
  in flight / queued with 4 in flight, QEMU TCG, polled:

  | CPU | disk | per block | queued, 1 in flight | queued, 4 in flight | load (1 min) |
  |---|---|---|---|---|---|
  | aarch64 | boot | 1652 us | 278 us | 190 us | 11 to 15 |
  | aarch64 | scratch | 1130 us | 212 us | 132 us | 11 to 15 |
  | x86-64 | boot | 2043 us | 376 us | 280 us | 12 to 13 |
  | x86-64 | scratch | 2439 us | 564 us | 247 us | 12 to 13 |

  One boot per CPU on a loaded host (seven agents). A run with 4 in flight is 7x to 10x over one
  command per block, and 1.3x to 2.3x over queued runs one at a time.
* Gates: `vm-e2e.sh` and `vm-e2e-x86.sh` pass with `ALL 34 AHCI`, 14.9 MB of heap free after every
  suite. `infer-e2e.sh` passes, including the legs that load and serve a model from SATA, which
  now goes through `read_run`. kernel-core tests (1140) and clippy, and the six `check-*.sh` pass. RISC-V runs no AHCI
  and its gate was not run.

## What this is not

* Reads only; one caller; a batch is waited for whole.
* The two boot invariants hold without NCQ too. What fails a boot whose disks do not queue is the
  timing line, which `vm-e2e.sh` and the x86-64 smoke test require (`queued 4 in flight`).
* The NCQ error log is never read, so the failing tag and the sense data are not reported.
* The foreign-tag check sees the last Set Device Bits FIS only (the HBA overwrites it), and
  `PxSACT` cannot show a bit the host did not set.
* The faults are proved against the hosted simulated controller only. QEMU does not lose, reorder
  or fail queued commands on request. No mutation was run on a booted image.
* The two new boot invariants compare bytes and count interrupts, so they would also pass on the
  one-command path; on a booted image only the timing line shows that the disks queued.
* The simulated COMRESET posts no signature FIS, so a `PxIS` bit landing after `reset` cleared it
  is not modelled, and no boot runs a COMRESET.
* QEMU's model, not silicon. CI's VirtualBox gate failed on the first version (2026-12-22): it took
  the FIS as arrived when its type byte in memory was `A1h`, and VirtualBox writes that byte as 0.
  The simulator now has that case. The interrupt group and the timing
  issue queued reads to every attached disk, the boot disk included (reads only).
