# ADR-314: one program's output is the next one's input

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-CON-016 (new)
**Builds on:** ADR-207 (a program's namespace calls are served off the CPU), ADR-286 (a program
writes only what its operator named), ADR-310 (a run's output goes into an object).

## Context

Seeded programs read objects by name. Feeding one program another's output took an object written
in between.

## Decision

* **`run A [TEXT] | B [TEXT]`.** Only a word that is exactly `|` splits the line. A trailing
  `> OBJECT` belongs to B.
* **One after the other.** A runs to its end with its output kept in its sink, then B runs and reads
  it. B is read and judged before A starts.
* **`SYS_READ_INPUT` (25), `(buf, len)`**: the next bytes of the input, 0 at the end, refused for a
  run handed none. The buffer lies in the stack page or one data page. It is admitted by the run's
  `fs.read` grant and served with the other namespace calls, without allocating.
* **The pipe carries no authority.** Each program's write list is its own arguments.
* **A that does not exit starts no B.** Its exit status does not matter.
* **The bound is the output sink, 256 bytes.** What did not fit is counted and said before B runs.
* **`sort` given no object** sorts its input and prints it.

## Evidence

* Host: `a_pipe_hands_the_first_programs_output_to_the_second` reads the input in pieces, checks
  what each program is handed and may write, the counted loss, a redirection after the pipe, every
  refusal before anything runs, and that a first program which did not exit starts no second.
* `scripts/console-e2e.sh`, on three machines: `run show manifesto | sort > piped` puts the lines of
  `manifesto` into `piped` in order.
* No boot invariant.

## What this is not

* **Two stages only.** A second `|` is refused.
* **Not concurrent.** A writes everything before B starts, and nothing blocks.
* **Not for `together`, `start` or console verbs.**
* **Only `sort` reads input.** `show` and `tally` take no notice of it.
* **256 bytes**, as ADR-310.
