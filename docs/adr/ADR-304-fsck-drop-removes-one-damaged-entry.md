# ADR-304: `fsck-drop` removes one damaged directory entry, by slot

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-FS-006 (new)
**Builds on:** ADR-035 (every mutation is one transaction), ADR-250 (operators own what they
create), ADR-288 (a damaged object is refused by name), ADR-294 (`fsck-repair`).

## Context

`fsck-repair` refuses while any entry is damaged. `rm` cannot take an entry whose extent leaves the
data area, and cannot name an entry whose name is bad, or choose between two entries with one name.
Such an entry blocked the repair for good.

## Decision

* **A verb of its own, `fsck-drop SLOT`.** It needs the console write authority and is classified
  `Destructive`, as `fsck-repair` is.
* **`fsck`'s own pass judges the slot**, and the verb runs that pass again before it writes. A slot
  is damaged when its name is bad, its extent leaves the data area, its bytes do not match its
  checksum or cannot be read, or it is not live but not empty. When two live entries share a name or
  a block, the one whose checksum vouches less for it is damaged (verified, then unchecked, then
  neither), and both are when they are trusted alike. A healthy slot is refused and nothing is
  written. `fsck` prints a line with the slot number for every damaged slot.
* **It writes the directory block alone, in one transaction.** The slot becomes all zeros. No block
  is freed or erased on the word of a damaged entry, so no other object's block can be lost.
  `fsck-repair` then returns the blocks that nobody claims.
* **It prints what was lost**: the slot, the name when printable, and the length and start block as
  the entry held them.
* **The machine records are kept.** A slot whose name field reads `.users` or `.owners`, live or
  not, is refused to everyone. Without `.users` the console opens to anyone, and without `.owners`
  every object is nobody's.
* **Ownership holds.** An operator is refused a slot whose name belongs to another operator. The
  owner line of a dropped object stays; a line naming no object owns nothing (ADR-250).

## Evidence

* Host: seven injected damages (start off the device, start on a neighbour, length into a
  neighbour, bad name, repeated name, lost "used" flag, checksum rot) each mark exactly that slot;
  healthy slots, slot 0 and a slot past the end are refused with no write; the drop is one
  journalled block and leaves the block map and the neighbour as they were; `repair` then succeeds
  and `fsck` is clean. A fault at each position of the commit leaves the directory wholly old or
  wholly new. A viewer, both machine records and another operator's object are refused.
* `scripts/console-e2e.sh`, on three machines: between the two boots the gate writes an entry with
  an extent off the device and leaks a block. The second boot is refused a healthy slot and the
  repair, drops the named slot, repairs, and `fsck` is clean.
* No boot invariant: the damage cases run on the host.

## What this is not

* **Not a repair of objects.** The dropped object is gone from the namespace.
* **The blocks are not erased.** After `fsck-repair` returns them they keep the old bytes until
  reused, unlike after `rm`.
* **A damaged machine record still blocks the repair**, and so does a damaged header. A damaged
  `.users` also leaves the console locked, so `fsck` cannot be run (ADR-288).
* **A record whose name itself is damaged is not recognised.** It is already read as absent, so
  dropping it changes no authority.
* **An object whose name is damaged has no owner line that matches**, so an operator may drop it.
* **A transient read error looks like damage**: an object the device cannot read is offered.
* **Two entries trusted alike that conflict are both offered.** The operator chooses; `fsck` cannot
  say which one is right.
