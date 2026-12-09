# ADR-280: Every weight encoding llama.cpp reads

**Status:** Accepted (2026-12-09)
**Requirements:** REQ-INFER-007 (new)
**Builds on:** ADR-273 (a language model in integers), ADR-279 (a model in halves and blocks).

## Context

ADR-279 read `F16`, `Q8_0` and `Q4_0` beside singles and refused every other tensor type by
name. The files people download are mostly something else: `Q4_K_M` and the rest of the
K-quants, the i-quants (`IQ4_XS`, `IQ2_XXS`, ...), `BF16` from training checkpoints, and the
newer FP4/FP8 formats. A machine that refuses them sends its operator back to another machine to
re-quantise first.

## Decision

* **All 29 encodings ggml can read weights back from.** `F32`, `F16`, `BF16`, `F8_E4M3`;
  `Q4_0`, `Q4_1`, `Q5_0`, `Q5_1`, `Q8_0`; `Q1_0`, `Q2_0`; the K-quants `Q2_K` to `Q6_K`; the
  i-quants `IQ1_S`, `IQ1_M`, `IQ2_XXS`, `IQ2_XS`, `IQ2_S`, `IQ3_XXS`, `IQ3_S`, `IQ4_NL`, `IQ4_XS`;
  the ternary `TQ1_0`, `TQ2_0`; `MXFP4` and `NVFP4`. `gguf::Encoding`'s discriminant is ggml's
  type code and `gguf::ENCODINGS` lists each with ggml's name, block size and type size. Still
  refused by name (`TensorType`): ggml's integer types, `F64`, and `Q8_1`/`Q8_K`, which ggml only
  computes activations in and never stores weights as; and every code ggml does not define.
* **Each block decodes to the singles ggml decodes it to, bit for bit.** `kernel-core/src/ggmlquant.rs`
  mirrors ggml's `dequantize_row_*` for each type, field by field. ggml computes in single
  precision, and every formula is a product of a half (or FP8) scale and small integers, exact
  in a single, with at most one addition after it. So the decoder computes the value exactly as
  an `i128` mantissa and a power of two and rounds ONCE, the way the hardware rounds (nearest,
  ties to even, subnormals kept). No floating-point instruction: the engine stays integer.
* **The engine is unchanged after the decoder.** ADR-279's `decode` now runs block by block
  through `ggmlquant::decode_block` into singles and converts each single to Q20 exactly as a
  tensor of singles is converted, under the same per-row accumulator proof. A non-finite scale
  makes its elements NaN, and NaN is refused at load (`NonFinite`).
* **ggml's lookup tables are copied, never retyped.** The i-quant grids, sign masks and the
  IQ4_NL/FP4 value tables (`kernel-core/src/ggmltables.rs`, 1,101 lines) are generated from
  `ggml/src/ggml-common.h` by `scripts/gen-ggml-tables.py`, which checks every entry count against
  the size the header declares and writes the commit and the header's SHA-256 into the file.
  `third_party/ggml-tables.pin` pins llama.cpp `4a31d3e` (2026-12-09).

## Evidence

* **Against ggml itself.** `docs/evidence/infer002/vectors.txt` is what ggml at the pinned
  commit, built CPU-only, answered (`make_vectors.sh`, `vectors.c` compiled `-ffp-contract=off`):
  for every encoding, two rows ggml quantised and decoded and four rows of random bytes it
  decoded, so every bit of every field is exercised, including patterns the quantiser never
  writes. `kernel-core/tests/ggmlquant.rs` decodes the same bytes: every single equal to
  ggml's (zeros of either sign and NaNs of any payload counted equal), 28 encodings x 6 rows x
  256 elements. The single rounding is checked against the host's own float arithmetic. The
  type codes were read once from ggml's `ggml.h` at the pinned commit; the vectors are keyed by
  name, so no test ties a code to its decoder.
* **Real files.** llama.cpp 0.8.0 (Homebrew) quantised the ADR-273 model with `llama-quantize
  --pure` to `Q4_1`, `Q5_0`, `Q5_1`, `IQ4_NL`, `BF16`, `Q2_0` and `MXFP4_MOE` (which writes
  `MXFP4`), and dequantised each back to singles (`--allow-requantize --pure FILE TWIN F32`). For
  all seven, the engine loads the quantised file and llama.cpp's twin to the same
  `Engine::weights_digest`, and both generate the same 64 tokens. These files were made on
  2026-12-09 and are not committed: the commands above rebuild them.
* **Hostile bytes.** Arbitrary bytes of every encoding decode without a panic or an arithmetic
  overflow (the test profile checks arithmetic); the generated hostile-model campaign still
  covers the reader over singles, halves, `Q8_0` and `Q4_0`.
* **The boot suite.** Family `infer` 15 -> 16 on all three CPUs: the same seeded bytes, 16 blocks
  per encoding, decode to one pinned SHA-256 over every single, on every CPU and on the host,
  where the decoder is held to ggml's answers. It decodes on the stack (one 256-byte block and
  256 singles). `scripts/conformance.sh`: 449 core behaviors (448 before).

## What this is not

* **Not real files in most encodings.** The real model's rows are 64 wide. Every K-quant, every
  i-quant except `IQ4_NL`, and `TQ1_0`/`TQ2_0` need rows of 256, so llama.cpp's quantiser falls
  back to another type for them; the installed `llama-quantize` offers no `NVFP4`, `F8_E4M3` or
  `Q1_0` target that ran (`Q1_0` exited with an error). Those decoders are proved against blocks
  ggml decoded, not against a whole model.
* **Not smaller in memory.** Weights are still decoded to four bytes each (ADR-279): a 2-bit
  model costs the heap its file plus the same model in singles. Computing directly on blocks is
  the rung that would change that, and the 8 MiB bound is unchanged.
* **Not llama.cpp's arithmetic on quantised files.** llama.cpp also quantises activations in
  its block products; the engine computes on the exact weights (ADR-279).
* **Not llama.cpp's shape rule.** As in ADR-279, the reader asks a whole tensor, not every row,
  to be a whole number of blocks (ggml's `gguf.cpp` asks every row); the boot fixture is 16 wide
  and depends on it, and the decoder walks elements, so a block spanning rows decodes the same.
* **Not faster.** Decoding happens once, at load.
