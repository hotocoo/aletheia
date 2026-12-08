# ADR-277: The inference engine on a port the model asks for

**Status:** Accepted (2026-12-09)
**Requirements:** REQ-INFER-004 (new)
**Builds on:** ADR-274 (the machine as an inference engine), ADR-275 (a model on any disk),
ADR-276 (a listening socket), ADR-265 (the network stops being guessable), ADR-235 (the console
over the e1000).

## Context

The inference mode of ADR-274 answers one place: the serial line. A machine that is an inference
engine and nothing else is of use to one operator at a terminal. ADR-276 gave the kernel a
listening socket, and left the mode without it: the mode is entered as the first disk is opened,
long before the boot reaches its network suites, so it had no network device at all.

Opening a port is a different kind of act from reading a serial line. Whoever can reach the port
can make the machine compute. So the question this ADR had to answer first is not how, but who
decides.

## Decision

* **The model decides.** A model asks to be served in one metadata key, `aletheia.serve.port`,
  an integer 1..65535 (`gguf::SERVE_PORT_KEY`). A machine with a network device and a model that
  does not carry the key opens nothing and brings no network device up: a device being present is
  not consent. `scripts/gguf-serve.py` writes the key into a copy of a model and changes nothing
  else; a model that already carries it is refused, not edited twice.
* **A key that is not a port is refused by name, and the model is still a model.** A string, a
  boolean, a float, zero, a negative number or a number past 65535 gives
  `NETWORK REFUSED: the model's aletheia.serve.port is not a port (1..65535) - serial only`. The
  serial line serves all the same. A file cut inside the key is `Truncated`, like any other.
* **The stack is proved before the port is opened.** The mode never reaches the part of the boot
  that proves `tcp`, `tcpconn`, `tcpnet` and `netguard`, so it runs those four suites itself and
  prints their counts. A suite that does not hold refuses the network by name.
* **The machine provides a door** (`appliance::Door`, one `netstatic::ModelDoor` per kernel). It
  brings the network device up, proves it with the suite the boot would have run (which takes the
  DHCP lease), and keeps it: virtio-net, else the e1000 on x86-64 and aarch64. It brings the
  entropy device up with it, because a listener's initial sequence numbers are keyed from the
  machine's network secret (RFC 6528, ADR-265) and that secret is drawn from entropy when there
  is any. The `SERVING` line says where the key came from. A machine with no device says
  `NETWORK REFUSED: this machine has no network device - serial only`.
* **One line in, two voices out.** A peer sends one line, the prompt. It receives what the serial
  line would print: the model's text behind `| `, control bytes dropped, then one `[infer]` line
  with the token counts, the stop reason and the digest. An answer is bounded at 8192 bytes, 256
  of them kept back for the machine's line so the model's text cannot crowd it out; what did not
  fit is counted and said. An empty prompt is `EmptyPrompt` and a line over 256 bytes is
  `PromptTooLong`, each sent to the peer as a refusal.
* **Nothing a peer sends is printed on the serial line.** The serial line reports the peer's
  address, the bytes asked, the cost and the digest. The operator's half-typed line is put back
  after the machine speaks over it.
* **The serial line is looked at first.** The network is looked at only when the serial line is
  idle: one bounded look, 64 polls of the device, while nobody is calling (`tcpnet::serve` with
  a wait of zero now takes one look instead of none). A peer that has called is seen through to its close.
* **The machine says the port is open to anyone**: `no authentication: anyone who can reach that
  port can use this processor`, once, as it opens.

## Evidence

* `kernel-core/tests/infer.rs`, five new tests: the key's nine readings and that it changes no
  token; a model that asks served on BOTH doors in one boot, the peer's digest equal to the
  serial line's and to the host's, every line the peer receives in one of the two voices, the
  peer's text absent from the machine's voice, and zero bytes allocated from the first idle read
  to the last (the serving look and every quiet one); a model that does not ask and two keys that
  are not ports each opening no door (the door's `open` is counted: zero); a model that asks on a
  machine with no network; an empty and an overlong prompt refused to the peer by name.
* `scripts/infer-e2e.sh`, live, on all three CPUs (virtio-net over MMIO on aarch64 and RISC-V,
  over PCI on x86-64), four sessions each: a client on the host dials the forwarded port and must
  receive the host's digest, with `0 B allocated, 0 clamps` on the serial `served` line, the key
  from `the entropy source`, and the serial line still refusing an overlong line afterwards; a
  network device and a model that does not ask (no word about the network, the client receives
  nothing); a key written as a string (refused by name, the client receives nothing); a model
  that asks and no device (refused by name). Two more legs serve from the start of a 16 MiB NVMe
  disk through an e1000, on x86-64 and on aarch64 behind the SMMU: the door reached from the PCI
  disk path, over the NIC a VMware or a real machine has. Measured 2026-12-09, release
  kernels, QEMU TCG, host load about 8:

  | leg | NIC | 507 tokens to a peer |
  |---|---|---|
  | aarch64 | virtio-net (MMIO) | 937 ms |
  | RISC-V | virtio-net (MMIO) | 774 ms |
  | x86-64 | virtio-net (PCI) | 779 ms |
  | aarch64, model on NVMe | e1000 behind the SMMU | 918 ms |
  | x86-64, model on NVMe | e1000 | 704 ms |

  The time is the generation, measured by the machine around the engine; the handshake and the
  delivery are not in it. During the first run another program on the workstation probed the
  forwarded port with an HTTP request: the machine answered its request line as a prompt and
  then served the gate's client, which is why the client retries.

* The aarch64, RISC-V and x86-64 boot gates, conformance and `scripts/tcp-e2e.sh` pass with the
  `tcpnet` change in place.

## What this is not

* **Not authenticated, not encrypted.** Anyone who can reach the port spends the processor and
  reads the answer in the clear. The kernel has a TLS client (ADR-151) and no TLS server. This is
  a port for a network the operator already trusts.
* **One peer at a time, one prompt per connection.** While a prompt is generated nothing else is
  looked at: a second peer waits in the device's receive queue or is lost, and the serial line is
  not read.
* **A silent peer holds the machine for up to thirty seconds.** A peer that completes the
  handshake and sends nothing, or stops taking its answer, is reset after `NET_PEER_SECONDS`.
  Until then neither the serial line nor another peer is served. A half-open connection is
  bounded by the retransmission budget in the same way. This is a named limit of a single-task
  mode, not a defended boundary.
* **No HTTP, no API.** One line of text in, text out. A client that speaks HTTP to the port has
  its request line answered as a prompt.
* **Not run under VMware or VirtualBox**, and no model disk is in the released package
  (ADR-275's limit, unchanged). AHCI disks and the RISC-V machine reach the same door; the
  combination gated beside virtio is NVMe with an e1000.
* **No speed claim.** The times above are QEMU TCG on a loaded workstation. They say the path
  works and allocates nothing, and nothing about any other engine.
