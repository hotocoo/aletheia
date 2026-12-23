# ADR-324: A closed window reopens

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-NET-017 (new)
**Builds on:** ADR-138 (the connection), ADR-316, ADR-317.

## Context

A receiver that read its bytes told the sender nothing, and a sender facing a zero window with
nothing in flight sent nothing. Each waited for the other until the caller gave up.

## Decision

* **A read that frees room is announced** once the window is at least
  `min(RECV_CAP / 2, MSS)` = 536 bytes larger than last advertised (RFC 1122 4.2.3.3).
* **A persist timer** runs while data is unsent, nothing is in flight and the peer's window is zero:
  one byte, first after one RTO, then doubling up to the existing `RTO_CEILING`. It has its own
  interval, so probing does not inflate the RTO, and it touches no congestion state.
* **The probe's byte is not counted in flight.** A peer that has room takes it, and its
  acknowledgement is accepted.
* **A peer that answers with a zero window is alive** and resets the retry count, also when data is
  still in flight. The connection does not end it. The caller's existing bound does: the turn
  budget of a console verb or TLS exchange, `peer_ticks` (30 s) for a listener slot, which probes
  and answers do not restart, and `CLOSE_RTOS` when a program closes.
* **A peer that answers nothing** ends after `MAX_RETRIES` = 5 probes, the existing budget.

## Evidence

* Host, `tests/tcp_reorder.rs`: the update lost and recovered by a probe across the sequence wrap;
  15 refused probes, backed off to the ceiling, connection kept; silence after them ends it; the
  update sent at 536 bytes and not at 535; the seeded wire with a reader that reads every 500
  ticks, 60 seeds, exact streams, 2124 probes.
* Broken on purpose and seen to fail: no update on read, the timer never firing, answers not
  resetting the count, no retry limit, the probe's acknowledgement refused, no ceiling.

## What this is not

* **No sender-side silly-window avoidance.** A small open window is filled as it is.
* **Probes go out only while the caller polls.** A program that makes no call sends none.
* **No boot invariant and no live leg.** The policy is proved on the host.
