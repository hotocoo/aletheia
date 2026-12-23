# ADR-327: A program exchanges datagrams with the address its operator typed

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-NET-018 (new)
**Builds on:** ADR-265 (unpredictable ports), ADR-301 (a program opens a connection), ADR-313 (a
program dials a name), ADR-328 (a run a person is using).

## Context

A program could speak TCP to the address typed after its name, and no UDP.

## Decision

* **Two calls.** `SYS_UDP_SEND(buf, len)` (23) and `SYS_UDP_RECV(buf, len)` (24). Neither takes an
  address. Grant: `net.connect`.
* **The same authority as TCP.** `ADDR:PORT` (or `NAME:PORT`, resolved before the program starts)
  grants that one destination. A `:PORT` grant and a `start`ed program are refused.
* **A run does datagrams or a connection, not both**: the first network call decides. Receiving one
  kind from the device discards the other's frames.
* **The local port is drawn as a connection's is** (ADR-265).
* **Heard only from the typed address and port to ours**, with a good checksum. Anything else is
  dropped and counted.
* **Lengths.** 1 to 512 bytes a call; 0 or more is refused as `BAD_LENGTH`. A receive answers the
  datagram's true length, so one longer than the buffer is known to be cut.
* **A queue of 4 datagrams** in fixed storage. When it is full the newest is dropped and counted.
* **The run's end says** how many were dropped, stray and for want of room, when any were.
* **`query ADDR:PORT TEXT`** is seeded: one datagram out, the first answer printed, 5 s of guest
  time to wait.

## Evidence

* Host (`kernel-core/tests/progudp.rs`): wrong port, wrong host, wrong destination port and a
  damaged checksum are not delivered and are counted; 700 bytes are reported as 700; the queue
  keeps the oldest four; a send, receive and close allocate nothing.
* `scripts/tcp-e2e.sh`, three machines and the e1000: `run query` prints a host UDP peer's answer;
  a datagram the peer sends first from another port does not arrive and is counted; a 600-byte
  answer is named as cut; a `start`ed `query` is refused.

## What this is not

* **No serving.** A program cannot receive from an address it was not handed.
* **No fragments.** Datagrams over one Ethernet frame do not arrive.
* **Heard only while the program calls.** Frames wait in the device's ring between calls.
* **One receive takes at most 512 bytes** of a datagram; the rest is gone.
* **The source address can be forged** by whoever sits on the path. The random local port is the
  only other check (ADR-176).
* **A silent peer is the program's to time out**: on the live console no budget ends a program that
  waits (ADR-328).
* **No kernel-heap measurement on a booted machine**; the no-allocation proof is the host's.
