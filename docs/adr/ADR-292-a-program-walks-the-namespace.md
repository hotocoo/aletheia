# ADR-292: A program walks the namespace

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-USER-019 (new)
**Builds on:** ADR-207 (a program reads the namespace), ADR-250 (ownership records), ADR-286 (a
program writes).

## Context

`SYS_FS_LIST` has had a number since the ABI was fixed and was refused every time. A program could
read an object only when somebody told it the name.

## Decision

* **`SYS_FS_LIST(after, after_len, buf, buf_len)` returns one name a call**: the first name after
  `after` in byte order, copied into `buf`. The result is `object length << 32 | name length`, 0
  when there is no later name, or `u64::MAX` when refused. `after_len` 0 starts the walk.
* **The cursor is a name, not a slot or a handle.** The kernel keeps nothing between calls. When the
  namespace changes during a walk, an object that stays for the whole walk is seen exactly once and
  no object is seen twice. One created or removed during the walk may or may not be seen.
* **Pointers are checked as a read's are.** The name is placed by the same rule, the buffer lies in
  the stack page or in one data page, and it must hold the longest name (40 bytes), so no name is
  cut.
* **The same visibility as a read.** The account record and the ownership record are not listed.
  The grant is `fs.inspect`, held by every program the console starts.
* **`tally`** is seeded: it walks the namespace and prints how many objects it saw and their bytes.
* **A range near the top of the address space is now refused.** Placing a buffer or name there
  overflowed an address addition in `SYS_FS_READ`, which a kernel built with overflow checks would
  have stopped on. The host test for this walk found it.

## Evidence

* Host: a walk across a removal and two creations sees each lasting object once and no private
  record; admission refuses a missing grant, a short buffer, a buffer in code or past the stack,
  an address that wraps, and a name outside, straddling or too long; a run with no namespace is
  refused; an unknown syscall number is not taken for a read.
* Boot suites on the three processors: two new invariants. `tally` counts two objects and 19 bytes
  with both private records present; five probe refusals and a run with no namespace are refused.

## What not

* **A walk costs one directory read a call**, so a full walk reads the directory once per object.
  The namespace holds at most 63.
* **No pattern, no metadata beyond the length, no ownership.** A program cannot ask who owns a name.
* **Names are visible to every program**, whoever its operator is, as their contents already are.
* **No snapshot.** A walk is not a picture of the namespace at one instant.
