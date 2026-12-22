# ADR-288: A damaged object is refused by name, and the namespace can be checked

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-FS-004 (new)
**Builds on:** ADR-035 (every mutation is one transaction), ADR-207 (a program reads the
namespace), ADR-248 (a read is one run), ADR-250 (operators own what they create).

## Context

The journal's checksum covers a transaction until it is applied, and nothing after that. A disk
that returned wrong bytes later had them printed by `cat` and executed by `run`, and nothing could
ask whether the directory and the block map still agreed.

## Decision

* **Each entry keeps a checksum in its flags word.** A slot has no spare bytes: the name takes 40,
  and `start`, `len` and `flags` eight each. Bit 0 of `flags` stays "used", bit 1 says a checksum
  is present, and bits 2 to 63 hold the low 62 bits of FNV-1a (the journal's own) over the 40-byte
  name field and then the object's bytes. A change to any single byte of either changes it.
* **One function writes an entry**, so `create` and `replace` cannot leave one without a checksum.
  Every mutation is still the same one transaction.
* **The format version stays 1.** An older kernel formats a disk whose version it does not know,
  so a bump would have destroyed it. The older kernel tests only bit 0, reads the new disk as
  before and verifies nothing. It rewrites a whole slot with flags of exactly 1, so what it writes
  is unchecked and never carries a stale checksum. This kernel reads an older disk as before:
  flags of exactly 1 mean unchecked, and the object gains a checksum when next written. Any other
  flags without bit 1 are damage, so losing that one bit does not turn a checked object unchecked.
* **A read verifies the whole object** and answers `FsError::Damaged`, which carries the name.
  `read_into` reads and checks every block even when the buffer takes only the start, so a program
  gets a prefix of an object that matched; on a mismatch the bytes already copied are zeroed. It
  still allocates nothing. A truncated read therefore costs the whole object.
* **`fsck`** reports, one line each, a bad header, a bad or repeated name, an extent outside the
  data area, extents that overlap, blocks owned but marked free, blocks marked used with no owner,
  and checksum mismatches, then `fsck: clean, N object(s), M unchecked` or
  `fsck: K problem(s), ...`. It takes the filesystem and the device by shared reference, allocates
  nothing in the filesystem, and is authorised as inspection. It may name `.users` or `.owners`,
  never their contents.
* **No block two entries claim is zeroed or freed.** `remove` and `replace` check the other
  entries in the directory block already in hand, in the same one transaction.
* **An extent is judged against the bitmap's range without overflow**, so a nonsense `start` or
  `len` is a refusal and not an arithmetic fault.

The checksum detects accident. It is not keyed: whoever can write the disk can recompute it.

## Evidence

* Host: a flipped data byte is refused by `read` and by a short `read_into`, which leaves zeros;
  flips of the name, the length, the checksum and both flags are found; bitmap flips in each
  direction, an overlap and a repeated name are reported; an entry without a checksum reads, is
  counted and gains one; with a `start` moved onto a neighbour or a `len` running into it,
  `rm` and overwrite leave the neighbour intact and checked, and `fsck` reports only leaks; `cat` and `cp` name the damaged object.
* Cost: a host release build reads a 248 KiB object, checksum included, at 1.08 ns per byte
  (400 reads, one run on a loaded machine), about 0.3 ms for the largest object. Emulated guests
  are slower per byte; their gate times were not compared with a build before this change.
* `scripts/console-e2e.sh`: `fsck` reports a clean namespace with nothing unchecked at the end of
  the first session and after the reboot, on three machines.

## What not

* **A program cannot tell a damaged object from a missing one**: `SYS_FS_READ` answers the same
  refusal for both, and the console names neither.
* **Some console paths do not say "damaged".** A damaged settings object is read as absent and is
  replaced by the next setting; a damaged `.owners` refuses changes as an unreadable record.
  `fsck` names both.

* **No repair.** A damaged object stays until it is removed or overwritten.
* **A damaged extent can still cost blocks, not another object.** `remove` and `replace` leave
  alone every block another live entry claims, so they neither zero nor free a neighbour. What the
  damaged entry really owned stays marked used with no owner, or is left unerased, and `fsck`
  reports it. A block no entry claims is trusted to the damaged one and zeroed. An entry whose
  `len` is damaged beyond one transaction cannot be removed (`TooLarge`). `create` still allocates
  by the bitmap alone, so a bitmap that calls an owned block free can still hand it out.
* **The block cache answers for what it holds.** Rot on the medium under a cached block is seen
  only once the block is read from the device again.
* **A damaged `.users` leaves the console locked**, as an unreadable one already did, and `fsck`
  cannot be run from a locked console.
* **The directory and the bitmap have no checksum of their own**: `fsck` cross-checks them.
* **No boot invariant.** The damage cases run on the host.
