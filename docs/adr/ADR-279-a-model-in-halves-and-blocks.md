# ADR-279: A model in halves and blocks

**Status:** Accepted (2026-12-09)
**Requirements:** REQ-INFER-006 (new)
**Builds on:** ADR-273 (a language model in integers), ADR-274 and ADR-275 (the machine as an
inference engine, on any disk).

## Context

ADR-273's reader refused every tensor that is not IEEE-754 single precision. Few published GGUF
files are: llama.cpp's own tools write halves (`F16`) and block-quantised tensors by default, and
its quantiser falls back to halves for a matrix whose rows are not a whole number of blocks. A
person holding the GGUF they downloaded could not use it without converting it back to singles
on another machine first.

## Decision

* **Three more encodings are read: `F16`, `Q8_0` and `Q4_0`.** `Q8_0` is a block of 32 elements:
  a half-precision scale, then one signed byte per element. `Q4_0` is a block of 32: a half
  scale, then 16 bytes whose low halves hold the first 16 elements and high halves the rest, each
  biased by 8. Every other tensor type, the K-quants among them (`Q4_K`, `Q6_K`, ...), is still
  refused by name (`TensorType`). A block-quantised tensor whose element count is not a whole
  number of blocks is refused by a new name, `TensorBlocks` (29 named refusals).
* **The engine computes with what it computed with before.** At load, every tensor that is not
  singles is decoded into Q20, the format a tensor of singles becomes, under the same per-row
  proof that no accumulator can overflow. A block element is `q x scale`, computed exactly in
  integers and rounded once to Q20, the way the same value read from a single is rounded. The
  arithmetic after load is unchanged, so every property ADR-273 proved for it holds as it was.
* **Decoded weights get room of their own, reserved once.** A tensor of singles is converted
  where it lies. Any other is decoded into room past the end of the file's bytes, and the model
  is pointed at the copy; a tied output projection moves with the embedding table it is. The
  appliance's bound counts the file and that room (`extent + 4 bytes per decoded element`,
  against the same 8 MiB), refuses from the header alone, and reserves both in one allocation
  before reading the tensors: on a heap that does not give memory back, growing the buffer later
  would cost the model twice.
* **A model's weights have a digest.** `Engine::weights_digest` is SHA-256 over every weight as
  the engine computes with it. Two files with one digest are one model to the arithmetic, however
  each was stored.

## Evidence

* **The decoder is llama.cpp's dequantisation, bit for bit.** The real model of ADR-273
  quantised by llama.cpp 0.8.0 (`llama-quantize --pure`, `Q8_0` and `Q4_0`) is pinned at
  `kernel-core/models/stories260K-q8_0.gguf` and `-q4_0.gguf`. Each holds three encodings: the
  blocks, halves for the five `ffn_down` matrices (172 wide, so the quantiser fell back), and
  singles for the gain vectors. llama.cpp then dequantised each file back to singles
  (`llama-quantize --allow-requantize --pure FILE TWIN F32`). Loading the quantised file and
  loading llama.cpp's twin give the engine the same weights: the host test pins both digests.
* **Like for like, the agreement is ADR-273's.** Against llama.cpp on the twin (same weights),
  greedy, 16 prompts of 200 tokens (`docs/evidence/infer001/reference-q8_0.txt`, `-q4_0.txt`):
  `Q8_0` 3200 of 3200 most-likely tokens and 16 of 16 continuations byte-identical; `Q4_0` 3198
  of 3200 and 14 of 16, both misses where llama.cpp's own top two logits are at most 0.004
  apart. 0 activations clamped.
* **On the quantised file itself llama.cpp answers by different arithmetic.** Its CPU product
  for block weights quantises the activations to 8 bits too. Against llama.cpp run on the
  quantised files: 3163 of 3200 most-likely tokens for both, 0 of 16 continuations identical,
  29 (`Q8_0`) and 30 (`Q4_0`) misses where llama.cpp's own margin is wider than 0.005 (at most
  0.085 and 0.104). That is the gap between llama.cpp's integer product and exact weights, not a
  decode error: the twin measurement above holds the weights equal.
* **Every half.** All 65,536 half bit patterns convert as the same value read from a single at
  0, 20, 24 and 32 fractional bits; infinities and NaNs are refused.
* **Hostile files.** The generated campaign now mutates the fixture stored as singles, halves,
  `Q8_0` and `Q4_0`, so the decoders' index arithmetic is under it too; the test fails unless
  mutated files of every encoding load and generate, not only reach the parser.
* **The bound.** A `Q4_0` model whose file fits the bound and whose decoded size does not is
  refused before a tensor block is read. Loading it allocates the probe, one buffer of file and
  room, and what the engine allocates for itself; a test fails when the single reservation is
  removed.
* **The boot suite.** Family `infer` 14 -> 15 on all three CPUs: the fixture stored as halves,
  `Q8_0` and `Q4_0` loads to the same weights, and the same pinned tokens, as singles holding the
  values its draws spell. The twin is built from the draws, not by the decoder. The six loads
  move the boot's gross heap figure by about 1.84 MB on every CI boot; what is free after every
  suite is unchanged (about 15 MB), because each engine is dropped before the next check.
* **Live.** `scripts/infer-e2e.sh` boots every CPU with the `Q4_0` model as its volume: the
  answer carries the digest the host computes for that file, `0 B allocated, 0 clamps`, and the
  volume is not written. 2026-12-09: PASS on aarch64, RISC-V and x86-64 with every earlier leg;
  the `Q4_0` model loaded in 11 to 15 ms and took 2,193,824 B of heap, against 1,948,064 B for
  the singles file. `scripts/conformance.sh`: 448 core behaviors on all three CPUs (447 before).

## What this is not

* **Not smaller in memory.** The decoded weights are four bytes each, as singles are, and the
  file's bytes stay beside them: a `Q4_0` model costs the heap its file plus the size of the same
  model in singles, more than the singles file alone. A model too large for the heap in singles
  is still too large. Computing directly on blocks is the rung that would change that.
* **Not llama.cpp's arithmetic.** On a quantised file the engine computes with exact weights,
  llama.cpp with quantised activations; their answers differ as the evidence says.
* **Not the K-quants.** `Q4_K_M` and its family, the most common downloads today, are refused by
  name. So are `Q4_1`, `Q5_0`, `Q5_1`, `BF16` and every other type.
* **Not llama.cpp's shape rule.** llama.cpp requires every row to be a whole number of blocks; the
  engine requires the whole tensor to be, and decodes elements in order. A file whose blocks
  cross rows, which llama.cpp would not load, is read here. The boot fixture is 16 wide and
  depends on that; no real file seen has such a tensor.
* **Not faster.** Decoding happens once, at load; generation is unchanged.
