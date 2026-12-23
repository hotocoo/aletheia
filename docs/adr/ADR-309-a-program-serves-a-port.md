# ADR-309: A program serves a TCP port

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-USER-023 (new)
**Builds on:** ADR-301 (a program opens a connection), ADR-276, ADR-289, ADR-295, ADR-305 (the
listener), ADR-287 (a waiting program sleeps), ADR-293 (Ctrl-C ends a blocking run).

## Context

A program could dial the address its operator typed. It could not be dialled.

## Decision

* **Two calls.** `SYS_NET_LISTEN(port)` (21) and `SYS_NET_ACCEPT()` (22). Bytes move with
  `SYS_NET_SEND` and `SYS_NET_RECV`. Grant: `net.connect`, the one network action.
* **Default deny, one port.** The line's first `ADDR:PORT` or `:PORT` word is the grant. `:PORT`
  serves that port and no other; `ADDR:PORT` dials. A run does one or the other, so send and receive
  are never ambiguous.
* **Why `:PORT`.** An address always has digits before its colon, so the two cannot be confused. An
  object may be named `:8080` (the filesystem allows a colon), so a word that grants the network is
  no longer also a write grant: a program may not write an object named `ADDR:PORT` or `:PORT`.
* **Accept is also "finish".** It closes the peer held, then holds the next established one, or
  answers "again". There is no close call. A peer finished with that has not ended in 3 s is reset.
* **The bounded `Listener`**, turned once per call: four slots, SYN cookies, the silent-peer
  eviction. The accepted peer is the one that gives way to nobody. `serve`, behind the console's
  `listen`, now uses the same receive and transmit code.
* **The run's end** flushes the last answer (two retransmission timeouts at most), then resets every
  peer and forgets the port. Ctrl-C ends the run like any other.
* **`echod :PORT`** is seeded: it answers each peer's first line with `echod: ` and that line, and
  ends on the line `quit`.

## Evidence

* Host: a served port takes the test dialer, hears it, answers, closes and waits for the next; the
  port is free after close; a held peer is reset at the run's end. A run reaches only the typed
  port, cannot also dial, and cannot write an object named like a grant. Admission refuses port 0,
  a port above 65535 and a missing grant.
* `scripts/tcp-e2e.sh`, three machines and the e1000: a `start`ed `echod` is refused; host clients
  are answered; Ctrl-C ends the server while it holds a silent caller, which sees its connection
  end; a second `run echod` serves the same port and ends on `quit`.

## What this is not

* **One port and one accepted peer a run.** Others wait in the listener's slots.
* **An idle server ends.** The 60 s sleep budget of a blocking run (ADR-287) is cumulative, so a
  server that waits 60 s in all is ended. Not for `start` or `together`.
* **No peer deadline for the held peer.** A silent one holds the program until the budget ends.
* **The port is heard only while the program makes network calls.** A program that computes or
  sleeps answers nobody, and frames wait in the device's ring.
* **The boot suites do not exercise the calls.**
