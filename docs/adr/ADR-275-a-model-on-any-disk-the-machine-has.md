# ADR-275: A model on any disk the machine has

**Status:** Accepted (2026-12-08)
**Requirements:** REQ-INFER-003 (new)
**Builds on:** ADR-274 (the machine as an inference engine), ADR-223 and ADR-225 (the NVMe and
AHCI drivers), ADR-228 (nothing but a marked scratch disk is ever written).

## Context

ADR-274 left two limits that together kept the mode on QEMU's virtio machines:

* **Only virtio-blk was asked.** VMware, VirtualBox and real machines present SATA disks behind
  AHCI, or NVMe. The released VMware image could not enter the mode.
* **The whole volume was read**, and a volume over 8 MiB was refused. A disk in a real machine is
  always larger than that, however small the model on it.

## Decision

* **Every disk is asked.** Beside the first virtio block device, the NVMe namespace and each ATA
  disk behind the AHCI controller are asked `enter_if_model` as each is opened, before the suite
  that follows it, on x86-64 and aarch64. The boot disk is one of the AHCI disks; it does not
  start with the GGUF magic, so the boot goes on to the next one. The first model found, in boot
  order (virtio, NVMe, AHCI ports ascending), is the one served.
* **Only the model is read.** `appliance::load` reads a 64 KiB prefix and parses the header with
  `gguf::parse_within`, which checks tensors against the volume's size without their bytes being
  present. A header that does not fit the prefix is `Truncated`, and the prefix doubles until it
  does. The header then says where the last tensor ends, and exactly that many blocks are read.
  The rest of the disk is never looked at. `MODEL_CAP` (8 MiB) now bounds the model, not the disk.
* **A vocabulary the prefix cannot hold is `Truncated`, not `TooMany`.** The reader used to
  refuse a token count the buffer had no room for as too many; with a prefix that is a reason to
  read more. A count over the declared bound is still `TooMany`, and nothing is reserved before
  either check.

The read-only rule of ADR-274 carries over unchanged: the NVMe and AHCI drivers only ever write a
disk whose serial is `ALETHEIA-SCRATCH` (ADR-228), and the mode calls no write at all.

## Evidence

* `scripts/infer-e2e.sh`, four new legs: the model at the start of a 16 MiB disk, attached as an
  NVMe namespace and as a second SATA disk behind AHCI, on x86-64 (q35, whose boot disk is on the
  same AHCI controller) and aarch64. Each must report `MODEL VOLUME: 4096 blocks`, the host's
  digest, `0 B allocated`, `0 clamps`, and leave the disk's SHA-256 unchanged. Measured
  2026-12-08, release kernels, QEMU TCG, host load about 3 to 6 of 16 cores:

  | leg | model loaded | 507 tokens |
  |---|---|---|
  | x86-64 NVMe | 18 ms | 641 ms |
  | x86-64 AHCI | 14 ms | 597 ms |
  | aarch64 NVMe | 58 ms | 1166 ms |
  | aarch64 AHCI | 26 ms | 866 ms |

  NVMe and AHCI are read one block per command, 290 commands for this model; virtio-blk reads in
  runs (9 to 10 ms, ADR-274).
* `kernel-core/tests/infer.rs`: `only_the_model_is_read_from_a_volume_larger_than_it` (a 16 MiB
  volume whose blocks past the model hold other bytes; the highest block read is the model's
  last), `a_header_larger_than_the_first_read_is_read_in_full` (the fixture with a 192 KiB
  metadata key the engine does not read: the prefix doubles, the answer is the fixture's own; the
  same file cut inside its header is `Truncated`),
  `a_model_over_the_bound_is_refused_before_its_tensors_are_read` (`NoMemory` from the header
  alone, no block past the bound read).
* The aarch64 and x86-64 boot gates, the VMware package gate and conformance pass with the checks
  in place: a disk that is not a model costs one block read.

## What this is not

* **Not run under VMware or VirtualBox.** What is gated is QEMU's AHCI and NVMe models, the same
  ones the driver suites run against. The released package carries no model disk and no `.vmx`
  that attaches one; an operator adds a SATA or NVMe disk whose first bytes are the model.
* **No partition table.** The model must start at the disk's first block. A model inside a GPT
  partition or a file system is not found.
* **RISC-V has neither controller wired**, so it finds a model on virtio-blk only.
* **One block per command** on NVMe and AHCI. A model of gigabytes would load slowly, and would
  not fit the heap anyway (`MODEL_CAP`).
* **The size bound is met with a lowered bound, not a large file.**
  `a_model_over_the_bound_is_refused_before_its_tensors_are_read` halves the bound under the real
  model; no file over 8 MiB is in the tree.
