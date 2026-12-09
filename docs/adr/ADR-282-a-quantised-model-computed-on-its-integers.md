# ADR-282: A quantised model computed on its integers

**Status:** Accepted (2026-12-09)
**Requirements:** REQ-INFER-009 (new)
**Builds on:** ADR-279 (a model in halves and blocks), ADR-280 (every weight encoding llama.cpp
reads), ADR-281 (a model larger than the heap).

## Context

ADR-281 runs a model whose decoded copy does not fit by keeping each matrix in its stored blocks
and decoding a row every time a product uses it. Each element went through ADR-280's exact
decoder: an exact value, rounded to a single, then the single rounded to Q20. On the host that
cost about 68 ms a token on the 15M model, against under 2 ms decoded, and under emulated RISC-V the
model answered at 2 tokens/s. The two encodings people quantise small models to, `Q8_0` and
`Q4_0`, are one half scale `d` and 32 small integers `k`: every weight is `k * d`.

## Decision

* **`Q8_0` and `Q4_0` rows are computed on the block's integers.**
  `ggmlquant::scaled_ints` reads a block as its 32 integers `k` and its scale as `m * 2^e`, the
  half's exact significand and exponent (`None` for a non-finite scale, which the load already
  refused). `infer::dot_scaled` multiplies a row by the activations block by block:
  * when the scale's quantum is no finer than Q20's (`e + 20 >= 0`), the block is one product,
    `(m << (e + 20)) * sum(k * x)`;
  * otherwise each weight is rounded as its single would be (`fixmath::scaled_magnitude`, the
    rounding `f32_bits_to_fixed` does, now shared) and multiplied.
* **The same weights, the same sum.** `k * m` is below 2^18 in magnitude, so the single
  `decode_block` produces is that value exactly, and its Q20 is the rounding above. Every product
  and addition is an exact integer, so grouping changes nothing: the row's sum, and every token,
  is the one ADR-281's decoded row gives. A block sum cannot overflow where the row's own does not
  (`|d * sum(k x)| <= sum(|w x|)`, which the load's per-row proof bounds).
* **Nothing else changes.** Other encodings keep ADR-281's row decode; the embedding row keeps
  `row_q20`; the decoded mode, the weights digest and the load are untouched.

## Evidence

* **Host.** `a_scaled_block_read_as_integers_is_the_block_decoded`: under every one of the 65,536
  half scales, every `Q4_0` quant and every `Q8_0` quant (the sweep covers all 256 bytes) is
  exactly `k * m * 2^e` as the decoder's single, and its Q20 from the integers is the one the
  single reads as; a non-finite scale gives no integers and a NaN single. The ADR-281 test still
  holds: the 15M model and the `F16`, `Q8_0` and `Q4_0` fixtures (rows that start inside a block)
  give the same weights digest and tokens on their blocks as decoded, and allocate nothing.
* **Faster on blocks.** 40 tokens of the 15M model on the host, release build: 68 ms a token on
  blocks before (load about 68), 6.5 ms after and 1.8 ms decoded (load about 8, one run).
  ADR-281's "63 ms against 7 ms" was taken another way; these three are one bench.
* **Both branches.** `infer::tests::a_row_on_its_integers_is_the_row_decoded` compares the sum
  with the decoded row's for both encodings, either sign, exponent fields 0 (subnormal) to 17 (every
  weight inside the Q20 the load proves), on rows that start inside a block; replacing the
  per-weight rounding with truncation fails it.
* **The boot suite.** Family `infer` stays 17: invariant 17 already runs the `Q8_0` and `Q4_0`
  fixtures on their blocks against the decoded model on all three CPUs, so it now holds this path.
  Conformance stays at 450.
* **Live.** `scripts/infer-e2e.sh`, every leg PASS (2026-12-09). The 15M model on its blocks at
  128 MiB answers with the host's digest (`a8c78506...`, 5 prompt + 123 tokens, 0 B allocated,
  0 clamps): aarch64 in 9.0 s (13 tokens/s, was 45 s at 2), RISC-V in 7.1 s (17 tokens/s, was
  52 s at 2). x86-64 at 256 MiB decodes, as before (33 tokens/s). These are an emulator's speeds
  on a shared workstation, not a claim about hardware.

## What not

* **Not the other block encodings.** The K-quants, the i-quants, `Q4_1`, `Q5_x`, `F16`,
  `BF16` and the rest still decode a row per use (`F32` never needed to).
* **Not as fast as decoded.** A block's integers are unpacked every time the row is used; on the
  host the 15M model on blocks is still about 3.6x slower a token than decoded.
* **Not a SIMD path or a second core.** Scalar integer arithmetic on one CPU; no speed claim
  against llama.cpp or Linux.
