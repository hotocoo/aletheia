# ADR-313: A program dials a name

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-USER-024 (new)
**Builds on:** ADR-176 (the resolver), ADR-178 (`nameserver`), ADR-301 (a program opens a
connection), ADR-309 (a program serves a port).

## Context

A program's destination had to be typed as an address.

## Decision

* **`run NAME host.example:80`.** When the first word of the line that grants the network is
  `NAME:PORT`, the console asks the `nameserver` for the name before the program starts, puts the
  first address in the name's place, and says which. The program is handed, and granted, that
  address only. It never sees the name and has no resolver call.
* **What counts as a name:** a hostname with a dot whose last label has a letter. So `10.0.2.999:80`
  and `key:1` are never sent to a server.
* **Who may ask:** `run` by an operator who may write, as `resolve` requires. `start` and
  `together` ask nothing.
* **A lookup that fails starts nothing**, and names why. So does a line that no longer fits in the
  argument limit with the address in it.

## Evidence

* Host: one question for the first granting word; none after an address or `:PORT`, for a mistyped
  address, for `start`, or for an operator who may not write; a failed lookup and an over-long line
  start nothing.
* `scripts/dns-e2e.sh`: `run dial aletheia.test:PORT` reaches a TCP peer on the host on the three
  machines and the e1000; a missing name and a forged answer start nothing. With the lookup turned
  off, the gate fails on aarch64.

## What this is not

* **No UDP for programs.** Syscalls 23 and 24 stay unused.
* **Only the first address** is tried.
* **The answer is where to dial, not whom to trust.** Plain DNS can be forged by whoever sits on the
  path (ADR-176), and the connection is plain TCP.
* **Any dotted `word.word:N` first on the line is looked up**, a file name followed by `:3` too.
