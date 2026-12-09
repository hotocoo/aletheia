# ADR-281: A model larger than the heap

**Status:** Accepted (2026-12-09)
**Requirements:** REQ-INFER-008 (new)
**Builds on:** ADR-274 (the machine as an inference engine), ADR-279 (a model in halves and
blocks), ADR-280 (every weight encoding llama.cpp reads), ADR-197 (a kernel heap that frees).

## Context

The inference mode held its model in the kernel heap, 16 MiB on every target, and refused any
model whose file plus decoded weights passed 8 MiB. ADR-279 decoded every quantised weight to
four bytes, so a quantised model cost the heap more than its file. Every published llama-family
GGUF the reader accepts is larger than that bound: the smallest, ggml-org's TinyStories 15M in
`Q4_0`, is 19 MB, and decoded it would be about 98 MB.

## Decision

* **The model's room comes from the frame pool.** A model past the heap's bound asks the
  machine for room (`Machine::grow`). Each kernel's `heap::grow` takes one contiguous run of
  free frames, the highest run in its page pool (`FrameAllocator::take_run_as`, every frame
  claimed in the ownership table; a held frame anywhere in a candidate run moves the search
  down, and a refusal changes nothing), and gives it to the heap as one free page run
  (`kheap::Heap::donate`, once per boot). The model's one buffer is then an ordinary heap
  allocation, freed like any other.
* **Decoded if it fits, computed on its blocks if not.** The loader asks first for the file and
  its decoded copy, then for the file alone. With only the file, `Engine::load_on_blocks` keeps
  every matrix in its stored blocks and decodes the row a product needs, through ADR-280's
  decoder, into one row buffer, each time it is used. Vectors (gains) are still decoded at
  load. The load still runs every weight through the per-row accumulator proof, and stores
  nothing. A row may start inside a block (the boot fixture's 16-wide rows in 32-element
  blocks), and is read from exactly the blocks its elements lie in.
* **Same weights, same tokens.** `Engine::weights_digest` hashes the Q20 a decoded copy would
  hold, so a model has one digest in either mode, and the arithmetic is the same.
* **Refused from the header** when the machine can give neither: no tensor block is read.
* **The mode is printed.** `[infer] loaded in N ms, N B taken, weights decoded` or `... weights
  computed on their blocks`; the live gate asserts the mode each machine must pick.

## Evidence

* **Host.** The 19 MB model, committed as `kernel-core/models/stories15M-q4_0.gguf` and pinned
  in `third_party/stories260K.pin` (ggml-org revision `499bc88`), loads in both modes to one
  weights digest and generates the same tokens; so does the fixture in `F16`, `Q8_0` and `Q4_0`.
  Generating on blocks allocates nothing. The loader asks for exactly the decoded size and then
  the file size, reads no tensor block when refused, and on blocks reserves one buffer of the
  file: the model is never copied. The hostile-model campaign alternates between the two
  modes. The frame-run search is tested for the highest run, a refused request that changes
  nothing, overflow and a pool without an ownership table; the donated region for a block
  larger than the heap, coming back on free, and coalescing.
* **The boot suite.** Family `infer` 16 -> 17 on all three CPUs: the fixture on its blocks is the
  fixture decoded (digest, tokens) and generating on blocks allocates nothing.
  `scripts/conformance.sh`: 450 core behaviors (449 before).
* **Live.** `scripts/infer-e2e.sh` boots every CPU with the 15M model as its volume and holds
  the answer to the host's digest (`a8c78506...`, 5 prompt + 123 tokens to the end of the
  model's 128-token context, 0 B allocated, 0 clamps). aarch64 and RISC-V at 128 MiB compute on
  blocks: 24,089,856 B taken, loaded in 633 and 690 ms, the answer in 45 and 52 s (2 tokens/s)
  under QEMU on this host. x86-64 at 256 MiB has room for the decoded copy and decodes:
  121,705,728 B taken, loaded in 831 ms, the answer in 3.3 s (36 tokens/s). 2026-12-09: PASS on
  all three CPUs alongside every earlier leg.
  These are an emulator's speeds on a shared workstation, not a claim about hardware.

## What this is not

* **Not faster.** On blocks a token decodes every matrix row again: on the host about 9x slower
  per token than decoded (63 ms against 7 ms for the 15M model).
* **Not any size.** The room is one contiguous run: a fragmented pool can refuse a model that
  fits by frame count. The pool is what the machine's memory leaves above the kernel (105 MiB
  on the 128 MiB QEMU machines). One donation per boot, one model.
* **Not a bound on what a header may ask.** A small file can declare a context and width whose
  key/value cache no heap holds; the cache is allocated from the heap with `try_reserve`, so the
  load is refused as `NoMemory`, but no host test drives that allocation (it would ask the host
  for hundreds of gigabytes).
* **Not llama.cpp's agreement on this model.** The 15M answers are the engine's own on both
  modes and on every CPU; no llama.cpp reference was taken for it.
