# ADR-276: A listening socket

**Status:** Accepted (2026-12-08)
**Requirements:** REQ-NET-010 (new)
**Builds on:** ADR-138..140 (TCP as a bounded client), ADR-233 (the learned retransmission
timeout), ADR-265 (keyed sequence numbers, 4-tuple matching, RFC 5961 resets, checked ARP).
Advances ALET-P2-020, whose row has said "no listening socket" since TCP arrived.

## Context

This machine could dial out and could not be dialled. Every network feature so far is a client:
`tcp`, `tls`, `https`, `resolve`. Three things were missing, and the third was not obvious:

* the two TCP states a client never reaches, LISTEN and SYN-RECEIVED;
* a link that receives from a station it did not choose and answers that station;
* **an answer to "who has this address?"**. The stack asked ARP questions and never answered
  one, so a peer on the wire had nowhere to send its first packet. Under QEMU's user network
  this is hidden, because the emulator learns the guest's address from the guest's own traffic.

## Decision

* **`Connection` gains the passive open.** `listen()` enters LISTEN and discards whatever an
  earlier connection left in the buffers and counters. `accept(segment, iss, now)` takes a bare
  SYN to this port, records the peer, and owes the wire one SYN+ACK; the initial sequence number
  is an argument because RFC 6528 keys it on the 4-tuple, which is only known now. The third
  segment must acknowledge exactly our SYN at the byte we expect, and may carry data.
* **A listener says nothing to what is not a SYN.** An acknowledgement, a reset, a SYN+ACK, a
  SYN+FIN and a SYN carrying payload are refused by name (`NotASyn`, `SynWithData`), counted,
  and nothing is sent back: no reset for a scanner to count. So is a SYN whose source no host
  can have (`NoSuchPeer`: the zero address, a broadcast or multicast one, this machine's own),
  which would otherwise be answered to everyone, to nobody, or to the listener itself.
* **A half-open connection is bounded in time.** While SYN-RECEIVED the 4-tuple check already
  refuses every other host, so one peer holds the port. Its SYN+ACK is retransmitted with the
  same backoff as a client's SYN, five times, and then the listener returns to LISTEN. A SYN
  from an address that never answers therefore costs the port about 6 s at the console's 200 ms
  timeout, not forever. An exact reset (RFC 5961) returns it to LISTEN at once (RFC 793).
* **One connection, one peer after another.** There is still one connection slot. A listener
  serves a peer, and `listen()` again serves the next. No backlog: a SYN that arrives while
  another peer is being served is refused as `NotOurs` and its sender retransmits.
* **`ServerLink` and `serve_once`** (`tcpnet.rs`): the link receives one datagram from any
  station with the station's hardware address, answers ARP questions about this machine
  meanwhile, and sends to a named station. `serve_once` listens, takes the first peer that
  completes the handshake, collects its request (whole at a line end, at the peer's close, or
  when the buffer is full), answers, and closes. The wait is bounded by the caller's clock as
  well as by turns, so it means the same on a fast machine and a slow one.
* **"Answered" means delivered.** `serve_once` succeeds only once the whole reply was
  acknowledged. A peer that asks and then resets, or stops acknowledging until the
  retransmission budget runs out, is reported as `the peer went away before the answer was
  delivered to it`. The first draft of this pump returned success as soon as the reply was
  staged; the review of this wave caught it, and
  `a_peer_that_goes_away_after_asking_is_not_reported_as_answered` fails on that draft.
* **`netguard::arp_answer`** answers a question about this machine's address to the station that
  asked, and nothing else. It is called from the listener's receive path, so the machine answers
  ARP only while a `listen` is waiting, which is exactly when a peer needs it; a sender that is a group or zero address, or is not the frame's own
  source, is not answered (the tests a reply's sender already had to pass).
* **`listen PORT TEXT`** on the console: wait up to 30 s for a peer to call (a peer that called
  has 30 s of its own, see the addendum), print who called and what it sent (shown, never executed, like `tcp`'s answer), answer `TEXT`, close. A write to the
  world, authorized and classified as one (`aletheia/src/console_ops.rs`: destructive, so the
  hosted Core asks for approval).

Both NICs implement `ServerLink` through one frame classifier (`tcpnet::arrival`), so virtio-net
and the e1000 agree on what a listener hears.

## Evidence

* Boot invariants on all three CPUs: `tcpconn` 18 → 25 (one SYN+ACK for a bare SYN; only the
  acknowledgement of its own SYN opens the connection; non-SYN segments refused by name with
  nothing sent; an unfinished handshake frees the port after the budget and nobody takes it
  meanwhile; an exact reset returns a half-open listener to listening; a second peer sees
  nothing of the first; fifty accept-serve-listen rounds allocate nothing), `tcpnet` 3 → 6 (a
  dialling peer answered through the station it called from; a port nobody calls costs the
  budget, by turns and by clock; a peer that never finishes leaves the listener listening),
  `netguard` 9 → 10 (the ARP answer, checked with the reply validator as the asker would run it).
  The non-SYN invariant also sends a SYN from each of the four impossible sources.
  Conformance 436 → 447.
* `scripts/tcp-e2e.sh`, inbound leg on aarch64, RISC-V, x86-64 virtio-net and x86-64 e1000-only:
  the operator types `listen 7777 aletheia-answers`; a Python client on the host dials through
  QEMU's port forward and sends a line; the console must print `listen 7777: 10.0.2.2:PORT sent
  20 byte(s), answered 16` and the line, and the client must receive the operator's text. Port 0
  is refused by usage.
* `kernel-core/tests/shell.rs`: the verb's output, its usage refusals, the named refusal on a
  machine with no network, and the role refusal.
* `kernel-core/src/tcpnet.rs` unit tests, over the same dialling peer in the behaviours the boot
  suite does not carry: a peer that asks and goes silent, and one that asks and resets, are both
  `ConnectionEnded` and read nothing; a stranger's lone SYN followed 400 turns later by a real
  peer ends with the real peer served and `half_open_dropped == 1`; a request with no line end is
  whole at the peer's close, and a three-byte buffer is whole when full.
* `tcpnet` invariant 4 measures the caller's heap around the whole served connection on each
  CPU: zero bytes.

## What this is not

* **The server pump's boot proof is this stack talking to itself.** The dialling peer in
  `tcpnet` invariants 4 to 6 (`tcpnet::dialer`) is this crate's own client `Connection`. That proves the join and
  self-agreement; the peer that is not this stack is the live gate's host kernel behind QEMU.
* **The live gate found the no-backlog limit by accident.** On one run another program on the
  host (a local model-server prober) dialled the forwarded port before the gate's client and
  sent `GET /api/version`. The guest served it correctly, named it and printed its 117 bytes;
  the gate's own client then had nobody listening. The gate now listens once more when the
  request it sees is not its own. A listener with a backlog would not need that.
* **No hostile inbound traffic live.** A SYN flood, a SYN with data and a bare ACK are proved on
  the host and at boot through the real parser. QEMU's user network cannot deliver crafted
  segments, so none is delivered live.
* **The ARP answer is not exercised live.** QEMU's user network never asks. It is proved against
  the same validator the stack applies to replies; a bridged or real network would exercise it.
* **No backlog, no second connection, no SYN cookies.** One peer at a time. A peer that half-opens
  repeatedly can hold the port most of the time; each hold is bounded and counted
  (`Served::half_open_dropped`, printed by `listen` when it is not zero), and nothing grows.
  The count is lost when nobody is served at all.
* **Not a socket layer.** There is no accept loop, no select, and no program-facing API: one
  console verb serves one peer and returns.
* **Not yet the inference engine's network door.** Serving prompts over TCP is now possible to
  build and is not built here: the engine's mode starts no network (ADR-274).
* **No TLS server.** The TLS stack is a client.

## Addendum (2026-12-08): what a pump needs before a server can loop on it

Written the same day, before anything was built on `serve_once`. Four things, one of them a bug
far older than this ADR.

* **The peer's FIN was never acknowledged.** Since ADR-138, a connection that reached TIME-WAIT
  marked the acknowledgement of the peer's FIN as due and then transmitted nothing: `poll_transmit`
  answered `None` in that state. Every peer of every conversation this stack has had (`tcp`, `tls`,
  `https`, the browser) retransmitted its FIN to a machine that had stopped answering, until its
  own timer gave up. No gate saw it, because each gate's peer had its answer by then. The
  acknowledgement is now sent once, and once more for each retransmitted FIN.
  `kernel-core/tests/tcp.rs` `the_peers_fin_is_acknowledged_once_and_again_when_it_is_retransmitted`
  fails on the old code.
* **The wait cut live peers.** `ServePlan::ticks` ended the pump in any state, so `listen` dropped
  a peer that called at second 29, mid-answer, with no reset. Each bound now has one owner: `ticks`
  bounds the wait while nobody has called; a half-open peer is bounded by the connection's own
  retransmission budget; a peer that completed the handshake has `peer_ticks`, restarted when its
  answer is ready. One that overstays is **reset** (`Connection::abort`), so it is told.
* **The pump is re-enterable.** `serve` leaves a listening connection listening, so a server that
  calls it again and again keeps its port between calls.
* **The answer can be computed from the request** (`Answer::Computed`), into a buffer the caller
  owns. `serve_once` is `serve` with a fixed answer.

The six `tcpnet` and twenty-five `tcpconn` boot invariants pass unchanged, by name and count.
Unit tests added in `kernel-core/src/tcpnet.rs`: a peer that connects and says nothing is reset
when its time is up and its own connection ends; a peer already being served is not cut by the
wait for a peer; one connection value serves a peer with a computed answer, waits out two silences
still listening, and serves a second.

Still not done: no TIME-WAIT linger. A listener that is asked to listen again forgets the last
peer at once, so a FIN retransmitted after that is not acknowledged a second time.
