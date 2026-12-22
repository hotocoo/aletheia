# ADR-305: A peer cannot hold the listener by staying silent

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-NET-013 (new)
**Builds on:** ADR-289 (the backlog), ADR-295 (SYN cookies), ADR-277 (the engine on a port).

## Context

ADR-295 kept forged SYNs from displacing a real peer. Four real peers that completed the handshake
and sent nothing still held every slot for up to 30 s each, and one address could take all four.

## Decision

* **Nothing changes while a slot is free or half-open.** Only a peer that returned its cookie, and
  would otherwise be dropped, can take the slot of an established peer. That peer is reset, so it
  learns it, and counted (`displaced`). A SYN alone displaces nothing.
* **A silent peer gives way after a grace.** `REQUEST_GRACE_RTOS` = 15 initial timeouts (3 s at
  200 ms). A client sends its request right after the handshake, and 3 s covers a lost segment's
  first retransmissions.
* **Progress is new request bytes, taken in order.** A peer whose request is not whole restarts its
  grace each time the request has grown by `REQUEST_PROGRESS_BYTES` = 32 since it last did, about
  11 bytes a second. Retransmitted and out-of-order bytes are never taken, so they do not count.
  Speed cannot be saved up: a large first segment buys one grace.
* **Why this is not cheap to fake.** A faker must keep sending new bytes on a real connection from
  an address that receives, and every such byte brings the request nearer to whole: 2048 bytes is
  the receive buffer, and the mode's request buffer is about 514. A whole request is answered, which
  ends the hold. `peer_ticks` (30 s) still ends it whatever was sent. The rate itself is small; the
  bound is what protects, not the price of a byte.
* **One address cannot keep another out.** A proved peer from an address that holds no slot takes
  one from an address that holds two or more, even a fresh or progressing one. An address's only
  slot is taken for silence alone. This is a share that applies only when a slot is needed, not the
  per-address limit ADR-295 refused: two connections from one address are left alone until a
  stranger finds the listener full.
* **The order of victims**: silent first, then the address holding most, then an unfinished request,
  then the longest without progress. **The peer being answered never gives way.** Time spent
  computing another's answer is not counted as silence.
* **A full listener sends a cookie only when some peer would give way to that address now.** A SYN
  that arrives earlier is dropped, as before, and the peer sends it again.
* **Without entropy nothing is displaced**: there are no cookies, so no peer is proved before it has
  a slot.
* Bounded state: four more words and one flag per slot, no allocation.

## Evidence

* Host, with a simulated clock: a silent peer keeps its slot until the grace and no longer, is
  reset, and keeps it while a slot is free; 32 bytes a grace keeps a slot, one byte does not, a
  whole request does; one address holding four fresh slots gives one up and cannot take it back;
  the answered peer and an unkeyed listener displace nothing; through `serve`, a real client behind
  four silent peers is answered before any overstays.
* Host: the inference mode's keyed listener (ADR-295 named it untested) serves a peer behind a full
  backlog of strangers' SYNs without asking for one sequence number.
* The new checks were run against broken code (no grace, no eviction for silence, progress ignored,
  any byte as progress, no share rule, a share of one, the answered peer evictable or unmarked, no
  reset, computing counted, no cookie when full, the mode's door without a key) and failed.
* `scripts/tcp-e2e.sh`: four host connections stay silent and a fifth sends a line and must be
  answered inside the guest's own wait. It passed on aarch64, RISC-V, x86-64 virtio-net and x86-64
  e1000, and failed on aarch64 with the eviction on acknowledgement removed (the other legs were
  not run broken).

## What this is not

* **Not protection against many addresses.** Four or more addresses that each send 32 new bytes
  every 3 s hold the listener until their 30 s run out, and can reconnect.
* **A slow honest peer can be displaced**: under about 11 bytes a second, or silent for 3 s, while
  the listener is full and another peer wants in. A person typing a line by hand is one.
* **Clients behind one translator share an address.** A stranger can take one of their slots when
  the listener is full, and they get at least one.
* **An address may still be first in line.** Whole requests are answered oldest first, so a
  newcomer waits behind the answers of those that were whole before it.
* **Time between two `serve` calls counts as silence.** While the inference mode answers a serial
  prompt nothing is received, so a waiting peer can look silent and lose its slot to a newcomer
  whose frame is read before the peer's own.
* **No boot invariant.** The policy is proved on the host; the boot suite's twelve are unchanged.
* **The live gate shows one address only.** QEMU's user network dials every host connection from
  10.0.2.2, so the share between addresses and the trickler are host proofs.
* **Without entropy the four silent peers still hold the listener**, as before.
