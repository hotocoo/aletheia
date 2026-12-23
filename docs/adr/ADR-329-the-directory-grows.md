# ADR-329: The directory grows, to 252 entries in four blocks

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-FS-009 (new)
**Builds on:** ADR-035 (every mutation is one transaction), ADR-288 (the version stays 1),
ADR-294/304 (`fsck-repair`, `fsck-drop`), ADR-312 (second copies).

## Context

One directory block held every name: 63 objects, of which each machine record with its copy took
two. A record's entry and its copy's entry were in that one block.

## Decision

* **Up to `MAX_DIR_BLOCKS` = 4 blocks, `MAX_FILES` = 252 entries.** The first stays where it was.
  Further ones are data-area blocks, taken one at a time, from the end of the area so first-fit
  extents are not cut up. Each opens with a magic and its index, then 63 entries. Block `k` holds
  slots `64 k + 1` to `64 k + 63`; slots 1 to 63 mean what they did.
* **Where they are** is in the header's spare bytes with a checksum, and in the header's copy at the
  end of the bitmap block. Of two good copies the one naming more blocks wins: the directory never
  shrinks. Neither good: `Corrupt`, never `NotFormatted`.
* **Growth is its own transaction**, three blocks (new block, block map, header), before the create
  or record write that needs the slot. It changes no name and no object's byte, so a cut between
  the two leaves a valid namespace. In one transaction a largest object would need 65 journal
  slots of 64.
* **Version 2 once grown, version 1 until then.** An image that never needs a 64th slot is left as
  it was. A mount never grows.
* **A record's copy goes in another block than the record** where one has room. The first growth
  moves the copies out of the first block in the same transaction.
* **Block map.** The further blocks are marked used, are never handed out or erased whatever the
  map says, and an entry whose extent covers one is damaged. A further block that lacks its magic
  is not read and blocks `fsck-repair`; one that is all zeros has nothing left to keep, and a mount
  names it again.
* **Lookups** hold one block at a time, allocate nothing and read at most four directory blocks
  after the header.

## Older kernels

* **ADR-312 kernels** see version 2 in both header copies: `Corrupt`, so they neither mount nor
  format.
* **Earlier kernels format any version they do not know** (ADR-288), and no header can stop that.
  So every commit record written on a grown image has the top bit of its first home index set.
  A kernel without this refuses the record as out of range while recovering, before it writes.
  This kernel strips the bit. On a persistent disk the boot's persistence witness then stops the
  machine. **Not covered:** the mark works only while block 0 holds a record that verifies. After
  a power cut in the first phase of a commit it does not, an earlier kernel reads on, sees version
  2 and formats. The same holds for its console on a disk that no witness mounted first.

## Alternatives

* **A larger fixed directory region** moves the data area: every existing image would need
  converting in place, with no journal room to do it atomically.
* **Growth into blocks past the end of the device** does not exist on a disk.
* **A chain of blocks** loses everything after one bad link and needs a read per link to find.
* **Directory as an object with an extent** needs contiguous space to grow and a move of all
  entries, more than one transaction for large ones.
* **Keeping version 1** would let an older kernel mount, show 63 names, call the further blocks
  leaked and, since ADR-308, erase them.

## Cost

Device reads and writes on the host, block cache aside:

| objects | `stat` reads (hit or miss) | `create` reads | `create` writes |
|---|---|---|---|
| 62 | 2 | 10 | 7 |
| 63 (grows) | 2 | 20 | 14 |
| 126 (grows) | 3 | 25 | 14 |
| 251 | 5 | 19 | 7 |

`fsck` compares entries pairwise by reading blocks again: about 8 reads an entry.

## Evidence

* Host: the 64th object grows the directory and every verb reaches it; an ungrown image is byte for
  byte unchanged by a mount; a cut at every position of growth and create leaves the old objects
  whole and the new one there or not; either directory block zeroed keeps the records; each header
  copy damaged is restored from the other, both damaged is refused without a write; a damaged
  further block stops the repair; duplicates across blocks are found and dropped by slot.
* `scripts/crash-e2e.sh`, on three machines: 78 objects written, the plug pulled, all whole and
  `fsck` clean; the record and its copy are in different blocks on the disk.

## What this is not

* **Not directories or a hierarchy.** One flat namespace, 252 names.
* **The directory never shrinks**, and a grown image never becomes version 1 again.
* **On an image that never grew, a record and its copy share the one block** (ADR-312's limit
  stands there). So does a record created later when only one block has room. Losing that block
  loses both, and the console stays locked.
* **Devices over 32256 data blocks whose map tail holds bits** cannot grow.
