# ADR-316: The TCP receiver keeps what arrives out of order

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-NET-014 (new)
**Builds on:** ADR-138 (the connection), ADR-265 (resets), ADR-233 (the timeout).

## Context

The connection dropped every segment that was not the next byte and waited for the peer to send it
again. One lost segment cost everything sent after it.

## Decision

* **Data inside the advertised window is put in the receive buffer at its offset** and recorded in a
  table of `HELD_RANGES` = 4 ranges, kept as offsets from `rcv_nxt`. It is delivered when the gap
  before it fills. The buffer is the one there already is; nothing is allocated, and holding moves
  neither `rcv_nxt` nor the window.
* **A byte once accepted or held is never written again.** A second, different copy of the same
  sequence numbers is how data is injected into a stream (one copy shown to a monitor, another to
  the receiver), so the first copy wins.
* **A segment needing one range too many is dropped** and acknowledged, as before. So is one that
  does not lie wholly inside the window.
* **Each segment ahead of a gap earns its own duplicate acknowledgement** (at most
  `DUP_ACKS_OWED_MAX` = 8 owed), sent without data so the peer can count it.
* **A resend that begins before `rcv_nxt` and carries something new is trimmed**, not dropped: a
  sender repacketizes what it resends.
* **A FIN ahead of a gap is ignored** (its data may be held); the peer sends it again. A FIN taken
  in order discards anything held past it.
* The reset rules (RFC 5961) are unchanged.
* **Fixed on the way:** an acknowledged FIN was still resent on the timer, so a connection that
  closed its sending half while the peer was still sending ended after five repeats.

## Evidence

* Host, `tests/tcp_reorder.rs`: two connections over a wire that loses, duplicates, reorders and
  delays, 30 000 bytes each way, 60 seeds, both sequence spaces wrapping: exact streams, 7363
  segments held. Hand-built segments cover what honest peers never send: conflicting overlaps, a
  full table, out of window, zero window, an early FIN, a FIN under held data, a reset over held
  data.
* Boot suite: invariant 9 now holds a segment, refuses to rewrite it and delivers it; the
  allocation invariant holds 200 segments ahead of a gap.
* Broken on purpose and seen to fail: held ranges not rebased (the property), held bytes
  overwritten (the overlap test and the suite), the FIN resent after its acknowledgement.

## What this is not

* **No selective acknowledgement.** The peer learns of one gap at a time.
* **No persist timer.** A sender facing a zero window sends no probe, and a receiver that reads
  sends no window update; a lost or missing update stalls the sender. Older than this change.
* **A stale, reordered acknowledgement can still set the send window** to an older value.
* **No live out-of-order leg.** QEMU's user network terminates TCP on the host and speaks to the
  guest in its own segments, so a host peer cannot reorder what the guest receives.
* **The retry budget still ends a connection** after five losses of the same bytes.
