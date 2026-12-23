# ADR-322: The terminal window keeps what scrolled off

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-GFX-020 (new)
**Builds on:** ADR-083 (the terminal window), ADR-093 (window resizing), ADR-246 (the lock covers the desktop), ADR-182 (nothing per event
allocates).

## Context

The terminal window's grid moved every row up with `copy_within`, so a line that left the top was
gone. `help` alone is longer than the window.

## Decision

* **A fixed ring, allocated at install.** `TextGrid::with_history` holds `TERM_HISTORY_LINES` (256)
  rows of `HISTORY_COLS` (160) bytes: 40 KiB, against a 16 MiB heap with a 2 MiB margin to keep.
  Only the terminal asks for it; panels and menus keep nothing. A fixed row width means a resize
  never reflows or reallocates.
* **The view is an offset, not a second screen.** `line`, the cursor and the console's `input`
  readout keep describing the live screen. Only painting reads the history.
* **Shift+PageUp / Shift+PageDown** move a page while the terminal holds focus. **The wheel** over
  the terminal moves three rows a notch (`EV_REL`/`REL_WHEEL`, now decoded).
* **Output and typing return the view to the bottom**, also typing that echoes nothing.
* **A shorter window keeps the cursor's row**; the rows above it that no longer fit go to history.
  Without history (the other windows) a resize keeps the top rows, as before.
* **A logout forgets.** A logout that locks the console first prints `ESC [ 3 J`; the terminal
  grid then overwrites its screen, its history and its resize buffer, also while its window is
  closed. A serial terminal that knows the sequence drops its own scrollback.

## Evidence

* Boot suite `textgrid` (three CPUs), invariants 8 to 10: the ring is bounded and does not move,
  the view walks it and leaves it, a resize loses nothing, a logout erases it.
* Host: the account test sees the logout send the sequence before its own message.
* Host: `output_and_scrolling_over_a_full_history_allocate_nothing` counts allocations over 1000
  lines, scrolls and repaints: none.
* `scripts/vinput-e2e.sh` and `scripts/desktop-e2e-dt.sh`: after `help`, Shift+PageUp and the wheel
  change the terminal's pixels on the display, and going down or typing restores them exactly.

## What this is not

* No gate logs out on a live machine.
* Only the terminal forgets. The file, browser and monitor windows and the editor's command
  history still hold what they held before the logout.
* No scroll bar and no position indicator.
* A `resolution` switch rebuilds the desktop and starts an empty history, as it does an empty screen.
* A window wider than 160 columns keeps only the first 160 of each scrolled row.
* The USB keyboard reaches the same chords; no gate drives them from it.
