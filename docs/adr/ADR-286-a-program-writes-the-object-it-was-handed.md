# ADR-286: A program writes the object it was handed

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-USER-017 (new)
**Builds on:** ADR-207 (a program reads the namespace), ADR-214 (several data pages), ADR-250
(operators own what they create), ADR-035 (replace is one transaction).

## Context

`SYS_FS_WRITE` has had a number since the ABI was fixed and was refused every time. A program could
read objects, print, draw and play, but nothing it computed could be kept.

ADR-250 left programs out of ownership because "they can only read". Giving them a write without
answering whose authority it uses would have undone that record.

## Decision

* **`SYS_FS_WRITE(name, name_len, buf, len)` replaces an object, whole**, or creates it. It is
  admitted under a per-run `fs.write` grant. The name is taken as a read takes one. The bytes lie
  wholly in the stack page or wholly in the data pages, which they may cross, never in code. The run
  loop serves it once the program is off the processor: it gathers the bytes, then replaces the
  object in one journal transaction, so a crash leaves the old contents or all of the new.
* **At most 64 KiB a write.** The journal records an object's old blocks and its new ones in one
  transaction, so an object written at this size can always be written again. A compile-time check
  ties the two.
* **A program may write only the objects named on its command line.** `run sort list` lets `sort`
  change `list` and nothing else. The operator already types the names, so no second syntax grants
  anything, and a program that misbehaves reaches what was pointed at.
* **It writes as its operator.** The ownership rules of ADR-250 decide whether a named object may be
  changed, and an object the program creates belongs to that operator. The operator's own `write`
  authority is required too. `.users` and `.owners` are refused whatever is named.
* **At most 64 writes a run.** Each is a transaction the console waits for. The console reports how
  many a run made.
* **`sort NAME`** is seeded beside the others: it orders the lines of an object and writes it back.
  An object larger than a page is refused and left as it was, because a read's buffer must lie in
  one page.
* **aarch64 programs are linked for 4 KiB pages.** The linker assumed 64 KiB and padded `sort`, the
  first program with more than a page of code and writable data, to 70 KB of every new disk; it is
  8 KB now.

## Evidence

* Host: admission refuses a missing grant, bytes in code, bytes running from the stack into the
  data, past the data pages, longer than the bound, and lengths and addresses that wrap; a write
  crossing two data pages arrives byte for byte; a page not handed over writes nothing;
  `a_program_writes_only_what_its_operator_named_and_may_change` covers names, ownership, the
  account record and the cap; a 64 KiB object is written twice over; a console that may not write
  hands out no writing, nor does `together`.
* Boot suites on the three processors: three new invariants. A program replaces an object it was
  handed; six refusals each leave it unchanged; `sort` orders its lines.
* `scripts/console-e2e.sh`: an operator runs `sort` on an object and reads it back in order, on the
  three machines.

## What not

* **Only `run` hands it out.** `start` and `together` still refuse every write: a background job
  outlives the command that started it, and its operator may log out meanwhile.
* **No append, no partial write, no listing, no handles.** `SYS_FS_LIST` is still refused.
* **A name in a sentence counts.** A program given free text may write an object whose name happens
  to be a word of it, if its operator may.
* **A write is not free as a read is.** It gathers the bytes into kernel memory for its duration; no
  storm invariant covers it.
* **Not a quota.** A run may write 64 objects of 64 KiB if that many are named and fit.
