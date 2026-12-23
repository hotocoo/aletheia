# ADR-317: The TCP sender recovers a lost segment without its timer, and slows down

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-NET-015 (new)
**Builds on:** ADR-138 (the connection), ADR-233 (the timeout), ADR-316 (the receiver keeps data).

## Context

The sender waited for its timer (200 ms at the console, doubled on each expiry) to resend a lost
segment. With `SEND_CAP` = 1024 at most two segments (536 + 488) were in flight: one loss could
draw at most one duplicate acknowledgement, never the three that fast retransmit needs, and a
congestion window (starting at 4 x 536 = 2144, never below a 1072 threshold) could bind only after
a timeout.

## Decision

* **`SEND_CAP` = 4 x MSS = 2144.** The smallest buffer in which a lost segment can be followed by
  three. It costs 1120 bytes a connection (3336 to about 4470) and 4480 a listener (four slots),
  all inside existing values; nothing is allocated.
* **Fast retransmit** on the third duplicate acknowledgement: same acknowledgement and window, no
  data, no SYN or FIN, something unacknowledged. No backoff; the timed sample is dropped (Karn).
* **Congestion window** (RFC 5681) in integer bytes: initial 4 MSS, slow start by at most one MSS
  an acknowledgement, then about one MSS a round trip; inflation during recovery; on a timeout one
  MSS, with the threshold at half the flight, not below 2 MSS.
* **The send window is not taken from an acknowledgement older than `snd_una`**, so a reordered one
  cannot close or reopen it.
* The timeout (RFC 6298) and Karn's rule are unchanged.

## Evidence

* Host, the ADR-316 wire (60 seeds, 30 000 bytes each way, 10 % loss): the same streams finish in
  87 254 ticks against 119 816 before, with 872 of 1544 retransmissions sent without the timer.
* Hand-built acknowledgements: two duplicates send nothing, the third resends the oldest segment
  once, a changed window does not count; after a timeout the window is one segment and grows; a
  late acknowledgement saying zero does not close the window.
* Broken on purpose and seen to fail: no fast retransmit, no window reduction on a timeout, the
  window taken from old acknowledgements.
* `tests/tcp.rs`, the 26-tick path: one round trip is now timed per 2144 bytes, not per 1024, so the
  variance settles in half as many samples per byte; its payload was doubled.

## What this is not

* **No partial-acknowledgement recovery** (RFC 6582): a second loss in the same window waits for
  the timer. No limited transmit, no restart window after idle.
* **A tail loss still waits for the timer**: fewer than three segments follow it.
* **Little effect today.** No sender in this tree streams more than a few hundred bytes (requests,
  short replies, TLS handshakes); this holds for the program that will.
* **Against a peer advertising 2048 bytes**, as this stack does, at most four segments are in flight
  and only the loss of the first draws three duplicates.
* **No boot invariant and no live loss leg.** The policy is proved on the host; QEMU's user network
  loses nothing.
