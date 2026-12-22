# ADR-301: A program opens a TCP connection

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-USER-022 (new)
**Builds on:** ADR-139 (where TCP meets the link), ADR-204 (grants), ADR-286 (a program writes what
it was handed), ADR-287 (a waiting program sleeps), ADR-293 (Ctrl-C ends a blocking run).

## Context

The console could open a connection and listen on one. A program could not reach the network at all.

## Decision

* **Three calls.** `SYS_NET_CONNECT(address, port)`, `SYS_NET_SEND(buf, len)` and
  `SYS_NET_RECV(buf, len)`. There is no close call: the console closes when the run ends.
* **Default deny.** The destination is the first `ADDR:PORT` word the operator typed after
  `run NAME`. A connect to any other address or port is refused. Without such a word, for a user
  who may not write (as the `tcp` command), under `start` and under `together`, every call is
  refused. The grant is `net.connect`.
* **No call waits.** Each one turns the wire once and answers with what is there, or "again". The
  run loop then puts the program to sleep for 10 ms, so the 60 s sleep budget of ADR-287 bounds a
  silent peer and Ctrl-C ends the wait. There is no second wait loop.
* **One connection a run, fixed buffers.** The slot is static in each target's `netstatic`. Nothing
  is allocated per call. A call carries at most 512 bytes, in the stack page or one data page,
  never the code page.
* **The slot is closed however the run ends.** Staged bytes and a FIN go out; a peer that has not
  finished within two retransmission timeouts is reset.
* **`dial ADDR:PORT TEXT`** is seeded: it sends the text and prints what comes back.

## Evidence

* Host: a connection over a real listening `Connection` sends, is told "again", receives, sees the
  peer close, and frees the slot; a silent peer is reset on close. Admission refuses a missing
  grant, the code page, an empty or oversized buffer, a range past a page and a port of 0. A run
  reaches only the typed destination and closes it. Each was broken on purpose and seen to fail
  (destination comparison, close at the end of a run, the reset, the slot reuse).
  A silent peer's sleeps trip the run budget (`must_wait` broken on purpose and seen to fail).
* `scripts/tcp-e2e.sh`: `run dial` is answered by a real host peer; a started `dial` is refused;
  Ctrl-C ends a `dial` waiting on a silent peer, the peer sees the connection end, and the next
  `dial` connects. With the FIN and the reset removed from `close`, the gate fails on aarch64.

## What this is not

* **No listening, no UDP, no names.** The operator types an address.
* **Not for background jobs or `together`.** They are handed no destination.
* **The boot suites do not exercise the calls.** The live proof is `tcp-e2e.sh`, which refuses a
  missing destination live but a wrong one only in the host test.
* **The 60 s bound is the sleep budget's**, not measured with a connection, and no check fails if a
  target's run loop stops calling `must_wait`.
* **Address resolution on connect and closing are waits with their own bounds**; Ctrl-C does not
  cut them short.
* **A short wait between polls.** A frame that arrives while the program sleeps waits in the
  device's ring; throughput is small.
