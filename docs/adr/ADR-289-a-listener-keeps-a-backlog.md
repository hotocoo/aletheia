# ADR-289: A listener keeps a backlog

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-NET-011 (new)
**Builds on:** ADR-276 (a listening socket), ADR-277 (the engine on a port), ADR-265 (keyed
sequence numbers, 4-tuple matching), ADR-227 (the e1000 carries the same stack).

## Context

ADR-276 gave the listener one connection slot. A second peer was refused until the first was done,
and a peer that half-opened again and again held the port most of the time.

## Decision

* **A `tcpnet::Listener` holds `LISTEN_BACKLOG` = 4 connections** in a fixed array. Nothing a peer
  does allocates or grows it. Each slot is the existing `Connection`, with its own receive buffer
  (2048 bytes) and send buffer (1024 bytes).
* **Segments are delivered by remote address and port.** A segment of no known peer may only open a
  connection, with a bare SYN; anything else from it touches no slot and nothing is sent back.
* **A full backlog replaces the oldest half-open connection; an established peer is never
  replaced.** Dropping the new SYN instead would let a flood that never stops retake each slot as
  it expired, so a real peer would have to win a race. With replacement a real peer is in as long
  as fewer than four strangers' SYNs arrive between its SYN and its acknowledgement. When all four
  slots are established, a new SYN is dropped and the peer retransmits it.
* **A half-open connection still expires on its own retransmission budget.** Expiry, an exact reset
  and replacement are each counted (`half_open_dropped`).
* **The oldest whole request is answered first.** A peer that is slow to finish its line holds a
  slot, not the others. Each established peer has its own time limit and is reset when it runs out.
  Time spent computing one peer's answer is not charged to the peers waiting behind it.
* **The wait cannot be extended by a flood.** A half-open connection that arrived before the wait
  ran out is seen through; a later one does not hold the caller.
* **The listener outlives one `serve` call**, so a peer that called while another was answered is
  answered by the next call. The inference mode keeps one for as long as its port is open. No
  inference code changed: it still generates one answer at a time.
* **`listen PORTxN TEXT`** serves N peers, one after another, N in 1..8 (`LISTEN_PEERS_MAX`), each
  with the 30 s wait `listen` already had. `listen PORT TEXT` is unchanged. The count is attached to
  the port so that TEXT keeps its meaning. When the command ends, peers still holding a slot are
  reset.
* **Sequence numbers are still keyed per connection** (RFC 6528), chosen only for a SYN that is
  admitted.

## Evidence

* Boot invariants on all three CPUs, through the real parser: `tcpnet` 6 to 9. Two interleaved
  peers, one still mid-line while the other is answered, each get their own line back in capitals
  through their own station; four SYNs from strangers fill the backlog first and three more come
  before every segment of the real peer, without end, and it is served without sending anything
  twice (the check fails when nothing is evicted); a stranger's RST and ACK with the right sequence
  number and port are refused and the peer is still answered. The interleaved case allocates
  nothing on the caller's heap. Conformance names the three.
* Host: one listener serves eight peers in turn on its four slots; a peer waiting behind an answer
  that takes twice its own time limit to compute is still served; the ADR-276 pump tests pass.
* `scripts/tcp-e2e.sh`: the operator types `listen 7777x2 aletheia-answers`; one host client sends
  half its line, a second connects and is answered, then the first finishes. The guest names both and
  both receive the answer. Run on aarch64, RISC-V, x86-64 virtio-net and x86-64 e1000.

## What this is not

* **No SYN cookies.** A flood that delivers four or more SYNs inside a real peer's round trip can
  replace that peer's half-open connection. The peer then believes it is connected and hears
  nothing, because a listener sends nothing to an unknown acknowledgement.
* **Four peers that complete a handshake and stay silent fill the backlog** for up to 30 s each.
  There is no authentication and no per-address limit.
* **Peers are answered one at a time.** While an inference answer is generated nothing is received:
  a second caller waits in the device's receive queue or retransmits. That it is then answered
  follows from the design and was not run as its own test.
* **No hostile inbound traffic live.** The flood and the strays are proved at boot and on the host;
  QEMU's user network cannot deliver them.
* **Not a socket layer.** No program can listen.
