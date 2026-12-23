# ADR-312: The machine records and the header have a second copy, and damage never opens the console

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-FS-008 (new)
**Builds on:** ADR-035 (every mutation is one transaction), ADR-244/247/250 (accounts, roles,
ownership), ADR-288 (a damaged object is refused by name), ADR-294 (`fsck-repair`), ADR-304
(`fsck-drop`), ADR-308.

## Context

A damaged `.users` left the console locked for good, so `fsck` could not run. A damaged header was
worse than that: `mount` called any bad header `NotFormatted`, which the boot's persistence witness
formats, and the console on all three targets formatted on any mount error. One flipped header bit
erased `.users` and opened the machine to anyone. A `.users` slot zeroed by damage read as
absent, which also means "no accounts".

## Decision

* **Copies.** `.users` and `.owners` each have a second directory entry and extent, named `/users`
  and `/owners`. `/` is refused in every caller's name, on this kernel and older ones, so no
  command or program can create, read, write or remove a copy. They are not listed. The record and
  its copy are written, and removed, in one transaction. The header's copy is at the end of the
  bitmap block, a different block from the directory, with a bit for each record ever written.
* **Restore at mount**, the only place a locked console can be reached from: a reboot.
  An intact record wins and rewrites a differing copy. Otherwise the copy is taken only if, where
  the record's entry is still there, the copy matches that entry's checksum, or its length and the
  bytes in its blocks. Anything else writes nothing.
* **Damaged is not absent.** A record that was written and has no usable entry answers `Damaged`.
  The console stays locked, no password opens it, and operators change nothing without `.owners`.
* **Only a blank device is formatted.** `mount` answers `NotFormatted` when neither header nor any
  plausible entry is there, and `Corrupt` when there is something it cannot trust. The three targets
  format on the first alone. On a persistent disk the witness refuses a `Corrupt` namespace and the
  machine stops before the console.
* **A damaged entry frees nothing** when a record is rewritten; `fsck-repair` erases and returns
  what is left (ADR-308). So after a restore `fsck` reports a leak, and until the repair the damaged
  blocks keep their old bytes.
* **The format version stays 1** (ADR-288). An image without copies mounts and gains them. The
  block map shrinks to 32256 bits to make room for the tail; 63 objects of at most 62 blocks,
  placed first-fit, never reach that far.

## Threats

* **Damage opens the console.** Closed for a lost header, a lost record entry and rot in either
  copy. See the first limit below.
* **Damage brings back an old password or role.** A copy goes stale only if a kernel without this
  one writes the record, since this one writes both. A stale copy is refused while the record's
  entry is there to disagree with it, and an intact record always overwrites it.
* **An operator forges or rolls back a record.** A copy's name cannot be given by anyone, and
  `fsck-drop` refuses it, as it does the record.
* **Power loss.** One transaction: both old or both new. A restore cut short runs again.

## Evidence

* Host: eight single damages restore the newest bytes, twice over; five double damages leave
  `Damaged`; a stale copy returns neither a password nor a role; a fault at every position of a
  record write and of a restore; a lost header restored from either side, refused without a write
  when both are bad. At the console, both copies bad leaves the session locked to the right
  password and to `passwd`.
* `scripts/crash-e2e.sh`, on three machines: a rotted record and header are restored and the
  password still opens the console; with both copies rotted it stays locked; with both header
  copies lost the machine stops at the persistence witness and formats nothing. The console's own
  arm, reached only when the witness passed, has no live check.

## What this is not

* **Not proof against every damage.** Both header copies lost on an image with no entry left, or
  the directory and bitmap blocks both zeroed, look blank and are formatted.
* **A stale copy is taken when the record's entry is gone too**: an older kernel changed the
  record, then its slot was wiped or its name damaged before this kernel mounted once.
* **One directory block.** A record's entry and its copy's entry are both in it. Losing that
  block loses both: the console stays locked.
* **An older kernel on this image** lists `/users` and `/owners`, reports them as bad names and
  lets `fsck-drop` take them.
* **An image this kernel never mounted** has no copy and no record of one, so a wiped `.users`
  slot there still reads as absent.
* **With both copies bad there is no recovery at the console.** The namespace is kept for
  recovery from outside. A damaged `.owners` leaves admins working and operators refused.
* **Not restored while running.** A record damaged during a session is restored at the next mount.
* **A copy costs a directory slot and its blocks.** An old image with a full directory or disk gets
  no copy, and can change a password only after something is removed.
* **The checksum is not keyed** (ADR-288): whoever can write the medium can write both copies.
