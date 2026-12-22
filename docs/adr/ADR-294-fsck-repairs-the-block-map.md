# ADR-294: `fsck-repair` rebuilds the block map, and only that

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-FS-005 (new)
**Builds on:** ADR-035 (every mutation is one transaction), ADR-288 (a damaged object is refused by
name).

## Context

ADR-288 finds a block map that disagrees with the directory and leaves it so. Leaked blocks never
came back, and `create` allocated by the bitmap alone, so a map calling an owned block free could
hand that block to a second object.

## Decision

* **A verb of its own, `fsck-repair`.** `fsck` still changes nothing and takes no argument. The
  hosted planner classifies a command by its first word, so a destructive form under `fsck` would
  have been planned as safe. It needs the console write authority, as `rm` does, and is classified
  `Destructive`.
* **It writes one block in one transaction**: the block map, replaced by the union of the extents
  of the live entries. No directory entry and no data block is written. With nothing to change it
  writes nothing.
* **It refuses, and writes nothing, on any other problem**: a damaged header, a bad or repeated
  name, an extent outside the data area, overlapping extents, a checksum mismatch, an object the
  device cannot read, or a slot that is not live but not empty. Each is printed first. A shortened
  length fails the checksum, and a lost "used" flag leaves a non-empty free slot, so neither gets
  its blocks handed back.
* **`fsck` reports that last case** (`slot N: not live but not empty`). A removed slot is all zeros.
* **`create` and `replace` count every in-range live extent as used**, whatever the map says, and
  the transaction they commit records it.

## Evidence

* Host: the repair changes only the block map past the journal, and a second run writes nothing; a
  fault at every position of its commit leaves the map wholly old or wholly new; rot, a shortened
  length, a lost flag, a start off the device and an overlap are each refused with no write;
  allocation over a map that calls owned blocks free damages nothing; a viewer is refused.
* Boot, on all three targets and on the drivers' scratch devices: `fs` 15 to 17 invariants (damage
  detected and repaired; repair of a damaged namespace refused with nothing written). The counts
  of the virtio-blk, NVMe and AHCI suites, which include these, rise by two.

## What this is not

* **Not a repair of objects.** A damaged object must first be removed or overwritten. An entry whose
  extent leaves the data area cannot be removed from the console, so it blocks the repair for good.
* **A slot that is not empty is evidence only until reused.** `create` takes the lowest free slot
  and overwrites it; a later repair then returns the blocks the old entry owned.
* **Returned blocks are not erased.** They may still hold an old object's bytes until reused. No
  read through the namespace returns them, because a new object is zero-padded, but the medium
  keeps them.
* **An entry without a checksum is believed.** A wrong length on such an entry cannot be seen.
* **A directory slot zeroed entirely by damage looks removed**, and its blocks are returned. Their
  bytes stay until reused.
