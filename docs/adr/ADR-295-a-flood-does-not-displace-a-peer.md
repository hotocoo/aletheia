# ADR-295: A SYN flood does not displace a real peer

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-NET-012 (new)
**Builds on:** ADR-289 (the backlog), ADR-265 (the network secret), ADR-277 (the engine on a port).

## Context

ADR-289 gave the listener four slots and let a new SYN replace the oldest half-open one. Four SYNs
inside a real peer's round trip therefore replaced that peer's connection. The peer believed it was
connected and heard nothing, because a listener sent nothing to an unknown acknowledgement.

## Decision

* **SYN cookies.** The initial sequence number of every SYN+ACK is the first four bytes of
  HMAC-SHA256 over both addresses, both ports, the peer's initial sequence number and a coarse time
  counter. The counter advances every `COOKIE_PERIOD_RTOS` = 80 initial timeouts (16 s at 200 ms);
  the current and the previous count are accepted, so a cookie lives 16 to 32 s.
* **A SYN replaces nothing.** With a free slot it is admitted as before. With none, the SYN+ACK is
  sent once and nothing is kept. With all four slots established it is dropped, as before, because
  no slot could back the promise.
* **An acknowledgement that returns the cookie opens the connection**, in a free slot or in place of
  the oldest half-open one. Only a host that receives what is sent to its address can do that. The
  proved SYN is replayed into the existing state machine; `tcpconn` has no second way to open. If
  every slot is established the acknowledgement is dropped in silence, so that the peer's
  retransmitted bytes get in once a slot is free.
* **Cookies are used for admitted SYNs too**, so a half-open connection that another peer's valid
  acknowledgement displaced can still come in with its own.
* **The key is derived from the network secret** (`NetSecret::cookie_key`), and only when that
  secret came from the entropy source. **Without entropy there are no cookies**: the listener keeps
  RFC 6528 sequence numbers and ADR-289's replacement. A key from the clock could be guessed, and a
  guessed key opens established connections from forged addresses, which is worse than the flood.
* **An acknowledgement of nothing held is reset** (RFC 793), at most `RESET_BURST` = 4 per
  `RESET_WINDOW_RTOS` = 5 initial timeouts, with or without cookies. A peer that was replaced or
  expired now learns it. A bad cookie is also counted (`cookies_refused`).
* **No MSS index is encoded.** This stack reads no option on either path
  and never sends more than 536 bytes, so there is nothing to remember.
* **No per-address limit.** It would have to allow at least two connections (the live gate dials two
  from one address), so two addresses would still fill the backlog, and every client behind one
  translator would share the allowance.

## Evidence

* Boot invariants, through the real parser: `tcpnet` 9 to 12. More strangers' SYNs than slots come
  between every two segments of the real peer, without end: with a key it is served and sends
  nothing twice, without one the same storm keeps it out. A forged acknowledgement number, a wrong
  sequence number, source port, source address, destination port and an expired cookie are each
  refused and counted, and the genuine one from the previous count opens. Resets stop at the bound.
* Each new check was run against broken code (cookie path off, refusal skipped, each hashed field
  left out, no rate bound, no eviction on acknowledgement) and failed.
* Host: with four established peers a SYN and a valid acknowledgement are both dropped, and nothing
  is reset; a replayed acknowledgement takes no second slot; a clock-seeded secret gives no key.
* `vm-e2e.sh`, `vm-e2e-riscv.sh` and `vm-e2e-x86.sh` hold all 12; `scripts/tcp-e2e.sh` passes on
  aarch64, RISC-V, x86-64 virtio-net and x86-64 e1000.

## What this is not

* **Not proof against guessing.** A blind acknowledgement is accepted with probability 2 in 2^32
  per try. Tries are not limited.
* **A cookie can be replayed** by whoever saw it, from the same address and port, while it is young
  and after its connection's slot was released. The request is then answered again.
* **A stateless SYN+ACK is not retransmitted.** If it is lost the peer sends its SYN again. If the
  peer's acknowledgement is lost, its first data opens the connection; data that does not start at
  the first byte is refused and reset. A peer that waits for the server to speak first would wait.
* **Not RFC 6528's clock.** With a key, the sequence number of one pair does not advance every
  4 microseconds; it changes with the peer's sequence number and the counter.
* **Four peers that complete a handshake and stay silent fill the backlog** for up to 30 s each,
  and a flood from real addresses can do that.
* **A flood still costs time**: one hash, one SYN+ACK sent to the forged address, per SYN.
* **A stream of bad acknowledgements spends the reset budget**, so a displaced peer may not be
  told. Each bad acknowledgement costs two hashes.
* **The inference mode's keyed listener is not run by any test**: the host door has no key.
* **No hostile inbound traffic live.** QEMU's user network cannot deliver it, so
  `scripts/tcp-e2e.sh` does not reach the stateless path.
