# ADR-321: The machine renews its DHCP lease

**Status:** Accepted (2026-12-23)
**Requirements:** REQ-NET-016 (new)
**Builds on:** ADR-234 (the lease), ADR-200 (the clock), ADR-285 (an idle core halts).

## Context

ADR-234 took a lease once. A lease that ran out left the machine speaking from an address the
server was free to give to another.

## Decision

* **A pure clock in `dhcp.rs`** (`Lease`): bound, renewing at T1, rebinding at T2, lost at the
  lease's end. Times are the caller's monotonic nanoseconds, counted from when the REQUEST was sent.
  T1 and T2 come from options 58 and 59, else half and 7/8 of the lease.
* **Absurd values.** A lease with no length, or under 60 s, is not taken. One over 7 days,
  0xFFFFFFFF included, is held as 7 days. T1 and T2 that are out of order, past the lease, or with
  T1 under 30 s fall back to the defaults.
* **The exchange.** Renewing is a unicast to the granting server, rebinding a broadcast. An answer
  counts only with our transaction id, our hardware address and, except while rebinding, the chosen
  server; it must grant the address held. The first exchange now also checks the hardware address
  and that the ACK comes from the server that offered.
* **Loss.** A NAK or the lease's end sets the address to 0.0.0.0. TCP, TLS, DNS and `listen` are
  refused by name (`dhcp::usable`). A new DISCOVER is tried after 4 s, doubling to 64 s. A renewal that goes
  unanswered is retried after half the time left, at least 60 s, never past the next boundary.
* **Who drives it.** The console loop, before it reads the next byte, so a typed line never runs on
  a lapsed address. Each question is waited for at most 500 ms, and an ARP question about
  this machine is answered meanwhile. The idle pass resets no wedged NIC. Nothing is allocated.
* **No conversation is interrupted**, because none is open there: every network verb finishes inside
  its own command, a program's connection is closed when its blocking `run` ends, and background
  jobs are handed no network.
* **An address change** therefore has no open TCP connection or listener to move or reset. Each new
  one is made from the address held at that moment.
* **The console.** `net` shows the state and the seconds left. `net renew` asks now and prints the
  outcome; it needs write authority. The planner's console operations know `net` with no argument,
  so a model cannot render `net renew`.

## Evidence

* Host (`dhcp.rs`, `lease_tests`): a simulated clock and server, through `take_lease` and
  `keep_lease`: unicast renewal at T1, lost answers, a server that was not chosen, broadcast
  rebinding, expiry, the DISCOVER back-off, a NAK, foreign transaction id and hardware address,
  the absurd values, the server's own T1 and T2, the ARP answer and the refusal once lost.
* Host (`kernel-core/tests/e1000.rs`): a heap-counting allocator shows the idle pass allocates
  nothing, and a forced step only the device model's copy of the one frame.
* `scripts/dns-e2e.sh`: `net renew` is answered by QEMU's DHCP server and `net` shows the lease
  bound, on each machine and NIC the gate drives.

## What this is not

* **Not on time on a halted console.** With no periodic tick (no desktop, no USB keyboard) nothing
  wakes the machine at T1; the step runs at the next interrupt, before the byte it brought is used.
* **Not during a long command.** `listen`, a blocking `run` and the inference appliance (ADR-277)
  do not step the clock. An address can outlive its lease until they return; the appliance never
  returns.
* **Expiry is not proved live.** QEMU grants a day and cannot be told otherwise; NAK, rebinding and
  expiry are proved on the host only.
* No ARP probe of a new address (RFC 2131 section 4.4.1), no DHCPRELEASE or DECLINE, no INIT-REBOOT.
* Transaction ids come from the clock and the MAC, not from the network secret.
