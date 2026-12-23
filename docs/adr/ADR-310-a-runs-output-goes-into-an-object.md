# ADR-310: a run's output goes into an object

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-CON-015 (new)
**Builds on:** ADR-204 (a program writes to the console), ADR-250 (operators own what they create),
ADR-286 (a program writes only what its operator named), ADR-293 (Ctrl-C ends a run).

## Context

What a program wrote to the console was shown once and gone. Keeping it meant a program that writes
objects itself, and every program that only prints would have needed that.

## Decision

* **`run NAME [TEXT] > OBJECT` replaces the object with the output; `>> OBJECT` adds it at the end**,
  with nothing put between. Only a word that is exactly `>` or `>>`, followed by one last word,
  redirects. `a>b` stays an argument. A `>` or `>>` word anywhere else is refused by usage.
* **The console writes, the program does not.** The redirection is cut off the line before the
  program is handed its arguments and before they become the list of objects it may write. A run
  gains no authority from it.
* **Refused before the program runs** when the console may not write, when the operator may not
  change the object (ADR-250), when the name is bad, and for the machine records `.users`, `.owners`
  and `settings`.
* **One transaction, when the program has exited**, whatever its status. A program that faults, is
  ended by Ctrl-C or is abandoned at its budget leaves the object as it was.
* **The bound is the run's output sink, `progout::CAPACITY` (256 bytes).** What did not fit is
  counted and said; the object holds what was kept.

## Evidence

* Host: `a_runs_output_is_redirected_by_the_console_alone` checks what the program is handed, that
  it cannot write the target, replace and append, the counted loss, a fault and a non-exit, every
  refusal before the run, the new object's owner, and that `write` keeps a `>` in its text. It fails
  with the program handed the whole line, with the exit condition removed, with the `settings` guard
  removed, and with the ownership check removed.
* `scripts/console-e2e.sh`: `>`, `>>`, a faulting program that leaves the object, and `>>` again,
  whose length proves it.
* No boot invariant: the rule is in the console, shared by the three machines.

## What this is not

* **Not for console verbs.** `ls`, `cat` and `grep` take no redirection.
* **Not for `together` or `start`.**
* **Not a large output.** 256 bytes a run; a larger sink is a change on all three machines.
* **`>file`, without a space, is an argument**, not a redirection.
* **A program that prints an error and exits has that error written**, as it is its output. There
  is no second stream.
