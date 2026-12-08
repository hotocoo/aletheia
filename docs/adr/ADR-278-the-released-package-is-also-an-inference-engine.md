# ADR-278: The released package is also an inference engine

**Status:** Accepted (2026-12-09)
**Requirements:** REQ-INFER-005 (new)
**Builds on:** ADR-274 and ADR-275 (the machine as an inference engine, on any disk), ADR-277
(the port a model asks for), ADR-235 and ADR-236 (the e1000 and RDRAND a VMware machine has),
REQ-REL-003 (the VMware package on every stable version).

## Context

ADR-275 made the mode reachable from the disks a VMware machine has and named what was still
missing: "the released package carries no model disk and no `.vmx` that attaches one". A person
who downloads the package could not see the mode without building a disk by hand.

Attaching a model disk to a VMware machine is not enough. The package's serial port is a file
(`serial0.fileType = "file"`): the machine can write to it and nobody can type into it. The
keyboard reaches the interactive console through the i8042 controller and an interrupt the
console brings up long after the disks are opened; the mode has neither, and its output goes to
the serial line, not the screen. So in VMware the mode of ADR-274 would boot, print `READY` into
a log file and wait for a prompt that cannot arrive. The only way in is the port of ADR-277.

## Decision

* **A third machine, not a changed one.** The package gains `aletheia-x86_64-infer.vmx` and
  `aletheia-model.vmdk`. The machine boots the interactive disk; the model disk is its second
  SATA disk. The two existing machines are unchanged and carry no model disk: opening them opens
  no port.
* **The packaged model asks for a port.** The model disk is `kernel-core/models/stories260K.gguf`
  (TinyStories 260K, MIT) with `aletheia.serve.port = 7777` written by `scripts/gguf-serve.py`,
  padded to whole mebibytes. Without the key the machine would be unreachable; with it the
  machine listens as soon as it boots.
* **The machine says what it is before it is opened.** Its display name in VMware's library is
  `inference engine: OPENS TCP 7777, NO AUTHENTICATION`. The package README says the same in the
  entry's heading, tells the reader where to find the address (the `[infer] SERVING on` line of
  `aletheia-infer-serial.log`), and says who can reach it: on VMware NAT, as shipped, the host
  and other machines on that NAT, not the LAN.
* **The packaged pair is booted before publishing.** The packager boots the packaged interactive
  VMDK with the packaged model VMDK as a second SATA disk and a forwarded port, and a client on
  the build host must receive the answer whose digest `kernel-core/tests/infer.rs` pins. The
  serial log must show the port the model asks for, sequence numbers keyed from the entropy
  source, `0 B allocated`, and no console prompt. The model disk's digest is taken before the
  boot and must be the same after it. With `REQUIRE_VERIFY=1`, as the release job sets, a package
  whose inference machine did not answer is not published.
* **The model disk is reproducible.** It goes through `normalize-vmdk.py` like the boot disks.
  Nothing with a time or a port number in it enters the package.

## Evidence

* `scripts/release-vmware.sh --version dev`, 2026-12-09: `RELEASE-VMWARE: PASS (package built AND
  booted)`. The packaged pair reached `READY` in 7 s, loaded the model from the SATA disk in
  22 ms, opened `10.0.2.15:7777` keyed from the entropy source, and served the client 507 tokens
  in 1243 ms (QEMU TCG, loaded host) with `0 B allocated, 0 clamps` and the pinned digest. Three
  defects of the verify step itself were found by running it and fixed: QEMU does not attach an
  ATA disk read-only (the digest check replaced it); the machine writes its `served` line after
  the client has its answer, so the step waits for that line before stopping the machine; and a
  machine that died before writing anything ended the script without a verdict. The last was
  proved fixed by giving QEMU a device that does not exist: the run ends
  `FAIL: the packaged inference machine did not open the port its model asks for`.
* `scripts/infer-e2e.sh`, one new leg (`x86-64 ahci e1000 door`): the asking model at the start
  of a SATA disk, an e1000, and RDRAND for entropy. This is the path the package takes, and it
  is not the one ADR-277 gated: by the time the AHCI disks are asked, the boot has already
  proved and kept the e1000, so the mode's door uses a device it did not bring up itself.
* `scripts/reproducible-release.sh`: two builds of the package, the model disk included, are the
  same bytes.

## What this is not

* **Not run under VMware.** What was booted is QEMU's q35 with the packaged disks. The
  `sata0:1` lines of the new `.vmx` have not been read by VMware, and what VMware's NAT leases
  and forwards has not been observed.
* **Not a way to type to the model.** In this machine the keyboard does nothing and the screen
  stays on the boot log. Prompts and answers travel over the port only.
* **Not a useful model.** TinyStories 260K writes children's stories. It is in the package
  because it is 1.2 MB and the engine has been measured on it. Any F32 `llama`-architecture GGUF
  up to 8 MiB can replace it (`scripts/gguf-serve.py`, then the first bytes of a SATA disk).
* **Not safe on a network you do not trust.** No authentication, no encryption, one peer at a
  time (ADR-277's limits, unchanged). Bridging the machine's NIC puts the port on that network.
* **Not a release.** This ADR changes what the next stable tag will carry. No tag was made.
