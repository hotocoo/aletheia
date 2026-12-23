# ADR-323: Text in the terminal window can be selected, copied and pasted

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-GFX-021 (new)
**Builds on:** ADR-083 (the terminal window), ADR-244/246 (accounts and the lock), ADR-303 (Ctrl-C from the window), ADR-322 (the terminal's history).

## Context

What the terminal showed could only be retyped. Pasted text is untrusted: a program or a page chose it.

## Decision

* **Drag selects, release copies.** A press on the terminal's text followed by a move to another cell highlights the cells between, inverted. A plain click selects and copies nothing. A selection of blanks keeps the old clipboard.
* **Shift+Insert pastes.** The key decodes to no byte of its own, so it can never turn into an interrupt (Ctrl+Shift+C decodes as Ctrl-C). Ctrl-C stays an interrupt.
* **A selection is of the view, and moving text drops it.** Output, typing's echo, scrolling and resizing all drop the highlight, and a drag they interrupt copies nothing. A scrolled-back view selects the history rows it shows. The clipboard is a copy of bytes and does not change with the screen.
* **One fixed clipboard.** `CLIP_CAP` = the line editor's `MAX_LINE` (256) bytes, allocated once with the terminal's history.
* **No line ending is ever copied.** Each row break becomes one space, trailing blanks go.
* **The console decides.** The desktop only latches the request. The console loop collects it when it has read everything typed, and `Session::paste` passes bytes 0x20 to 0x7E alone to the line editor. It never submits, cancels or completes a line. On a locked console and at a password prompt it is refused by name.
* **A logout forgets.** `ESC [ 3 J` (ADR-322) also erases the highlight, the clipboard and a waiting request.

## Evidence

* Boot suite `textgrid`, invariant 11: click, drag, copy, one paste per request, highlight dropped by output, clipboard erased by a logout, `used_bytes()` unchanged.
* Host: `a_paste_types_printable_bytes_only_and_is_refused_where_secrets_are` offers all 256 byte values; `a_selection_is_of_the_view_and_moving_text_drops_it` counts no allocation.
* `scripts/vinput-e2e.sh`: a drag changes the terminal's pixels, Shift+Insert types the copied prompt and no line is submitted.

## What this is not

* Only the terminal window. No paste into the browser, the editor or a program, and no copy from them.
* The first column and the first and last text rows lie partly in the resize grips: a drag can end there but not start there.
* A wrapped long line is copied with a space at each wrap.
* A drag does not scroll the view.
* A request made while a command runs is honoured at the prompt after it. Keys typed after the chord but before the console collects it are read first.
* No gate pastes at a password prompt or a locked console on a live machine; the host test does.
