# ADR-320: A text editor is an ordinary program

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-USER-025 (new)
**Builds on:** ADR-216 and ADR-217 (a program's keys and pointer), ADR-286 and ADR-300 (a program
writes the object it was named), ADR-292 (the listing).

## Context

A person could read an object and replace it from the console, but could not edit one.

## Decision

* **`edit NAME`** is seeded beside the other programs and built from `userland/src/edit.rs`. It has
  no authority they do not have: it reads and replaces the object named on its line, in a 320 x 172
  one-bit window showing 19 lines of 40 cells and a status line (name, line, column, `changed`, the
  last save's result). It draws with the kernel's public-domain `font8x8` table, compiled into it.
* **Keys.** Typing, Enter, Backspace, Delete, the arrows, Home and End arrive as the console's
  bytes. Ctrl+S, Ctrl+Q, Page Up and Page Down reached no program, so the desktop sends them, only
  while a program's window holds the keyboard, as bytes 0x80 to 0x83 the decoder never emits, in
  the same queue as the text. The console's alphabet is unchanged. A click places the cursor.
* **Never cut or altered.** An object over 4096 bytes (one page, the most a read takes) or holding
  anything but printable ASCII, tabs and newlines is refused on the console and left alone. An
  insert past 4096 bytes is ignored. A name that does not read is new only if the listing lacks it.
* **Saving** replaces the object whole. A refused save shows `NOT SAVED` and keeps the text.
  Ctrl+Q with unsaved changes asks once.
* **Use `start edit NAME`.** A background job writes what `start` named (ADR-300) and has no
  run budget. It still has a job's limits: 64 saves in all, no save while the console is locked or
  under another login (ADR-300), and memory reclaim may end it (ADR-238). What it says when it
  refuses an object is printed when the job ends.

## Evidence

* Host (`kernel-core/tests/editbuf.rs`): 60,000 random edits against a `Vec<u8>` model; refusals;
  movement, scrolling, clicks, torn escape sequences; the live gate's exact keys.
  `kernel-core/src/appwin.rs`: which chords are window keys.
* `scripts/desktop-e2e-dt.sh`, aarch64 and riscv64: `start edit memo` is typed into through the
  virtio keyboard and clicked, saves, does not quit on one Ctrl+Q with an unsaved letter, quits on
  the second, and `cat memo` prints exactly the saved text.

## What this is not

* **`run edit NAME` is not a safe way to edit.** A blocking run is abandoned after 64
  timer-ended slices (ADR-201) or 60 s asleep (ADR-287). The first attempt at the gate, on a loaded
  host, lost the editor to the slice budget while typing. The budgets are not changed here.
* **Closing the window loses unsaved text.** Ctrl+W and Alt+F4 are the desktop's and do not ask.
* **At most one page**, ASCII only; no selection, copy, undo or search; a tab shows as one cell.
* **A new object is created only by saving.** Quitting without typing creates nothing.
* **A resized or maximized window is not redrawn to fit.**
* **Not proved live:** x86-64 (no editor step there), the refusals, a failed save, Page Up past a
  screenful.
* **A full input queue (32 bytes) drops keys**, and a cut escape sequence may then type its letter.
