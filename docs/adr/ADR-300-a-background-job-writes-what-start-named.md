# ADR-300: A background job writes what `start` named

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-USER-021 (new)
**Builds on:** ADR-286 (a program writes the object it was handed), ADR-213 (background programs),
ADR-244 and ADR-250 (console accounts and ownership), ADR-238 (reclaim).

## Context

ADR-286 gave the write to `run` alone: a background job outlives the command that started it, and
its operator may log out meanwhile. In the code, a job's program already held the `fs.write` grant,
but its turn was handed read-only services. Handing every turn a writable namespace would have let
any job write any name, and building the services from whoever is at the console would have been
worse: a logged-out console is role `Admin` with no user, which ownership does not restrict.

## Decision

* **`start` keeps what it hands out, in the job's table entry**: the words after the name, the
  operator and their role, and a count of writes. It hands this out only when the operator may
  `write`, as `run` does. A job handed nothing writes nothing: `together`, an autostarted program
  (ADR-221) and `start NAME` with no words.
* **Each turn writes under that job's own entry.** The turn wraps the console's services with the
  job's entry (`progout::JobTurn`), so one job cannot use another's names.
* **The checks and the transaction are `run`'s.** The console's side calls the same
  `RunServices::write_object`: a named object, not `.users` or `.owners`, ownership judged at the
  moment of the write, one journal transaction, at most 64 KiB. The limit of 64 writes is over the
  job's whole life.
* **A job writes only while its operator is at the console.** On a locked console, under another
  login, or after the operator's role changes, the write is refused and the program is told. The
  job is not ended. When the same operator logs in again in the same role it may write again.
* **A grant is a name, not an object.** An object removed or renamed between two turns is created
  again under the granted name; the renamed object is not covered. If somebody else then owns the
  name, the write is refused.
* **The last writer wins.** An object the console writes between a job's read and its write is
  replaced by the job's bytes, whole.
* **No write outlives a turn.** An admitted write is served in the same turn, after the program
  leaves the processor and before anything else runs, so `kill` and reclaim never find one pending.
  Both drop the entry with the job.
* **The console says so.** After a turn that wrote, it prints
  `jobs: a background program wrote NAME` and the desktop is refreshed as after a typed line.

## Evidence

* Host: `a_background_job_writes_only_what_it_was_handed_while_its_operator_is_there` covers names,
  no entry, lock, another user, a changed role, removal, the account record and the count across
  turns; `start_hands_a_job_the_objects_on_its_line` runs the console's `start` and idle loop.
* Boot suites on the three processors: two new invariants. Of two `probe write` jobs the one handed
  `note` replaces it and the other does not; on a locked console the write is refused.
* `scripts/console-e2e.sh`: an operator runs `start sort jobsorted` and the console reports the
  write and the job's end, on the three machines.

## What this is not

* **Not a lock or a version check.** A job that read before the console wrote overwrites what the
  console wrote.
* **Not revocable by itself.** There is no command that takes a job's names away; `kill` does.
* **Logout does not end a job.** It keeps running and reading, as before.
* **A name in a sentence counts**, as for `run` (ADR-286).
* **Write authority is judged at `start`.** Ownership is judged at each write; the operator's own
  `write` authority is not asked again, only that the operator and role are the same.
* **A write in the background delays typing** for the length of one journal transaction.
