# ADR-273: A language model in integers

**Status:** Accepted (2026-12-08)
**Requirements:** REQ-INFER-001 (new)
**Builds on:** ADR-010 (nothing is claimed that a gate does not run), ADR-063/198 (the kernel
heap and what an allocation costs on it), ADR-161 (remote input is an adversary and gets a
campaign). ADR-274 puts this engine in charge of the machine.

## Context

The operator asked for a mode in which the machine is an inference engine for a language model
and nothing else: no operating system between the model and the processor. That needs an engine
that can run inside the kernel, and the kernels have three properties that rule out the usual
one:

* **No floating point.** aarch64 is built soft-float, `kernel-core` uses none, and nothing here
  proves that floating-point or vector state survives a trap. A transformer is normally all
  floating point.
* **A heap where allocation is a measured cost.** Anything allocated per event is found by a storm
  sooner or later (ADR-086..089).
* **Three CPUs that must agree.** Every contract here is proved on aarch64, x86-64 and RISC-V.
  Floating point makes "the same answer on three CPUs" a matter of rounding modes and fused
  multiplies.

## Decision

`kernel-core` gains a transformer that computes in integers.

* **`fixmath`**: `exp`, sine, cosine and a square root over Q30 fixed point, and a reader that
  takes an IEEE-754 single's value from its bit pattern with shifts alone.
* **`gguf`**: a bounded reader for the container llama.cpp uses. It accepts version 3, the
  `llama` architecture, the `llama` (SentencePiece) tokenizer and F32 tensors, and refuses
  everything else by name (28 named refusals, counting an unreadable volume). Every count, length and offset is checked against
  the bytes present before it is used; nothing is reserved in proportion to a number the file
  merely claims; a tensor the engine does not know is refused, because a model with a bias the
  engine ignored would compute something nobody trained.
* **`infer`**: the engine. RMS normalisation, rotary position embedding, grouped-query attention
  over a key/value cache, a SwiGLU feed-forward layer, greedy decoding, and llama.cpp's
  SentencePiece tokenizer (highest-scoring neighbouring pair first, leftmost among equals, byte
  tokens for what the vocabulary cannot spell).

Formats: activations are Q16 in an `i32`, clamped to ±1024 with every clamp counted; weights are
Q20 in an `i32`, **converted in place** from the file's singles, so a model occupies the bytes it
arrived in; attention scores are Q30 and probabilities Q24.

Three properties follow from integers, and each is gated:

1. **One answer on every CPU.** The same prompt yields the same tokens on aarch64, x86-64,
   RISC-V and the host. The boot suite pins the SHA-256 of the token ids as one constant.
2. **Nothing allocated per token.** Everything the engine will use is reserved while the model
   loads (with `try_reserve`, so a model that does not fit is a named refusal and not a panic).
3. **No accumulator can overflow, proved per model.** While a tensor is converted, each row's
   absolute sum is checked against the budget the activation clamp leaves (65536.0: a row at the
   budget times an activation at the clamp is 2^62). A model that fails is refused as
   `AccumulatorOverflow`. The normalisation sum, the query-key product and the attention average
   are bounded by declared limits on width (8192), head width (1024) and the clamp.

## Evidence

Measured against llama.cpp 0.8.0 on karpathy's TinyStories 260K model
(`kernel-core/models/stories260K.gguf`, MIT, pinned in `third_party/stories260K.pin`).
`docs/evidence/infer001/reference.c` asks llama.cpp's own library for token ids and logits, on the
CPU, greedily; `reference.txt` is what it answered and is what the tests read, so they need no
llama.cpp.

| | result |
|---|---|
| tokenizer, 22 prompts (spaces, tabs, UTF-8, invalid UTF-8, 256 bytes) | 22 of 22 identical to llama.cpp |
| most likely next token, 16 prompts × 200 generated positions | 3199 of 3200 agree |
| whole 200-token continuation | 15 of 16 byte-identical |
| activations clamped | 0 |
| bytes allocated generating 64 tokens (gross, counted by the allocator) | 0 |

The one disagreement is at a position where llama.cpp's own two highest logits are 0.001 apart;
the test accepts a disagreement only where that gap is at most 0.005, and pins the counts above
exactly, since integer arithmetic gives them on any host.

* `kernel-core/tests/infer.rs`: the rows above; the fixed-point functions against the host's
  floating point (`exp` to 2e-8 over [0, 22], sine and cosine over 4096 radians, the square root's
  floor over 200,000 values, weight conversion over 200,000 bit patterns); the boot suite on the
  host; and a campaign of generated hostile model files (`a_hostile_model_file_never_panics_the_engine`,
  under `scripts/property-campaign.sh`'s seed, 64 files per campaign case: the test's own default
  is 2048 files, of which 1950 are refused and 98 run, none panicking with overflow checks on; CI
  runs 4096 and the nightly 32,768).
* `kernel_core::infersuite::infer_suite`, family `infer=14` on all three CPUs
  (`scripts/vm-e2e.sh`, `scripts/vm-e2e-riscv.sh`, `kernel-x86_64/scripts/smoke-test.sh`, and
  VirtualBox's required list). The boot image carries no trained model, so the suite builds a
  fixture: a complete GGUF file with a 16-token vocabulary and weights from a fixed sequence. It is
  a test vector, not a language model. On it the suite proves the four math functions, the reader's
  refusals (a file cut at every byte of its header; a foreign container, version, architecture or
  tensor type; a tensor outside the file, off its alignment or over another; a non-finite,
  oversized or overflowing weight), the tokenizer, the pinned digest twice, zero bytes allocated
  across eight generations on the machine's own heap, and the context as a hard bound.
* `scripts/conformance.sh` names the 14 invariants (422 → 436).

## What this is not

* **Not faster than llama.cpp.** This is scalar integer arithmetic; llama.cpp uses the
  processor's vector unit. No speed claim is made. Vector arithmetic in the kernel needs trap
  paths that save vector state, and is an open rung.
* **No GPU.** There is no GPU compute path any gate here can exercise, so none is written
  (ADR-010). The engine runs on the processor.
* **Greedy decoding only**: no temperature, top-k or seed. One sequence at a time.
* **One architecture and one tensor type.** Quantised (Q4/Q8) GGUF files, other architectures,
  other tokenizers (BPE) and a RoPE base other than 10000 are refused by name, not approximated.
* **Agreement is measured on one small model.** 3199 of 3200 is a fact about TinyStories 260K.
  A larger model has more near-ties and deeper stacks; its agreement has to be measured, and its
  activations may reach the clamp, which the engine counts and reports.
* **The whole model is held in the heap**, so a model must fit the kernels' 16 MiB heaps with
  its key/value cache. Mapping a model from frames instead is an open rung.
