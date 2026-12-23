# ADR-308: A block that `fsck-repair` returns is erased before it can be reused

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-FS-007 (new)
**Builds on:** ADR-035 (every mutation is one transaction), ADR-294 (`fsck-repair`), ADR-304
(`fsck-drop`).

## Context

`rm` zeroes what it frees. `fsck-repair` did not (ADR-294, ADR-304): a returned block kept the old
object's bytes on the medium until something else was written there.

## Decision

* **The zeros and the freed bit are one transaction.** A block is marked free only by the commit
  that also writes it as zeros. Before that commit it is still marked used, so the block map itself
  records that it is not yet erased, and a repair interrupted by power loss is simply run again.
  Erasing first in separate writes, or freeing first, would each leave a window.
* **Only blocks no entry claims are erased.** The repair still refuses unless every live entry is
  whole, so what the entries claim is known.
* **63 blocks to a transaction** (`ERASE_PER_COMMIT`), the journal's bound less the block map.
  Owned blocks that the map calls free are marked used by the first one.
* **A bit past the end of the device** names no block; it is cleared and nothing is written.

## Threat

A person with the medium reading what a removed or damaged object held. Closed for the home blocks
`fsck-repair` returns. The order rules out a block that is free, unerased and unrecorded.

## Evidence

* Host: with 69 leaked blocks full of bytes and one owned block marked free, a fault at every
  position of the repair leaves every free, unowned block zero and both objects intact; a second
  repair finishes the work. A repair of exactly one transaction commits once.
* Boot, on all three targets and the drivers' scratch devices: invariant 16 of the `fs` suite now
  plants bytes in the leaked block and requires zeros after the repair. The count is unchanged.

## What this is not

* **The journal is not scrubbed.** Its slots keep copies of recently written blocks until reused,
  after `rm` as after this.
* **Not a secure erase of the medium.** A flash device may keep the old cells.
* **The bytes are gone for good.** An entry dropped by `fsck-drop`, or zeroed by damage, could have
  been recovered by hand until the repair ran; now the repair ends that.
* Blocks returned by an earlier kernel's repair are already marked free and are not revisited.
