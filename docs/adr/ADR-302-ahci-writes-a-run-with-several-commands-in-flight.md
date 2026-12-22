# ADR-302: AHCI writes a run of blocks with several commands in flight

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-DRV-030 (new)
**Builds on:** ADR-296 (a run write has no order), ADR-297 (queued reads), ADR-266 (a command left
with the device wedges the driver).

## Context

ADR-297 queued AHCI reads only. A journal commit on a SATA disk still wrote its payload slots and
home blocks one WRITE DMA EXT at a time, although ADR-296 says the blocks of a run have no order.

## Decision

* **`write_run` sends WRITE FPDMA QUEUED** over the same slots, frames, tables and batch engine as a
  read run, with the same negotiation and depth. The bytes are copied into the driver's own frames
  before the doorbell. Without NCQ it is one WRITE DMA EXT per block, as before.
* **The same rules hold.** A disk without the scratch serial is refused without a command. A queued
  and a non-queued command are never outstanding together. A batch is answered whole before the next
  is posted and before the caller can flush; a failed batch posts nothing further. No flush moves.
* **After a reported error the NCQ Command Error log (10h) names the failing command.** The engine
  is restarted, one READ LOG EXT of one page is sent, polled and bounded by the command budget, and
  then the port is recovered by COMRESET as before. The log is believed only if its bytes sum to
  zero, its NQ bit is clear, its tag is one that was issued and its status has ERR set. It is kept for a report
  (`last_ncq_error`) and nothing indexes with its values. It applies to read batches too.
* **Silence reads no log.** A lost completion or a foreign tag wedges the port as before.

## Evidence

* Host (`kernel-core/tests/ahci.rs`, 33 tests): queued writes in order and reverse, 512 B and 4 KiB
  sectors; the one-command-per-block fallback; refused disk and range with no command; an error in
  the middle of a batch leaving the first command's blocks old or new and naming tag 1; an all-zero log or one with a
  bad checksum, a foreign tag, the NQ bit, or a refusal naming nothing while the port recovers; a
  failed first batch posting no second; a lost write completion; write timing that changes no byte.
* Boot: the run invariant also writes 48 blocks as one run, reads each back alone and refuses a run
  off the disk; the refusal invariant covers `write_run`. The family count does not change.
* Timed and reported (not gated), 48 blocks, one command per block / queued with 1 in flight /
  queued with 4 in flight, scratch disk, QEMU TCG, polled:


  | CPU | per block | queued, 1 in flight | queued, 4 in flight | load (1 min) |
  |---|---|---|---|---|
  | aarch64 | 1436 us | 353 us | 196 us | 18 to 20 |
  | x86-64 | 808 us | 190 us | 166 us | 16 to 20 |

  One boot per CPU on a host shared with other builds.
* Gates: `vm-e2e.sh` and `vm-e2e-x86.sh` pass with `ALL 36 AHCI`. RISC-V runs no AHCI and its
  gate was not run. The kernel-core tests (1184), clippy and the six `check-*.sh` pass.
* Mutations, each made to fail a host test: no W bit, the read opcode for a write, no frame copy,
  no scratch check, no range check, no batch offset, a batch error ignored, no log read, no
  checksum, NQ or tag check on the log, a log read that waits on the interrupt, no COMRESET after
  the log. No mutation was run on a booted image. The boot gates ran before the
  log's ERR check and offset names were added; only the hosted tests reach that code.
* `vm-e2e.sh` and the x86-64 smoke test require the `wrote ... queued 4 in flight` line.

## What this is not

* The faults are proved against the hosted simulated controller only. No boot fails a queued write,
  reads the error log or runs a COMRESET, and no gate cuts power under an AHCI disk.
* No kernel prints the named command: `last_ncq_error` has no caller outside the host tests.
* The log is never used to complete the commands that did not fail: the whole batch still fails.
* The boot invariant compares bytes, so it would also pass on the one-command path; on a booted
  image only the timing line shows that the disk queued.
* QEMU's model, not silicon. An emulator's times.
