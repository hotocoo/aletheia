# ADR-283: Every processor works on the model

**Status:** Accepted (2026-12-22)
**Requirements:** REQ-INFER-010 (new)
**Builds on:** ADR-021 / ADR-028 (the other processors), ADR-273 (the integer transformer),
ADR-281 (a model larger than the heap), ADR-282 (a quantised model computed on its integers).

## Context

Every kernel starts the machine's other processors, proves the cross-core substrate on them and
then parked them for the rest of the boot. The inference engine computed on one. On aarch64 it could
not have done otherwise: a volume holding a model is met in the block-device suites, and there
those ran before the SMP suite.

## Decision

* **A crew, not a scheduler.** `kernel_core::crew::Crew` shares one job: a function run once for
  each part `0..parts`. Parts are TAKEN, by whoever is free, the caller among them, never assigned.
  A processor that is asleep, slow to wake or gone costs speed and not the answer.
* **The job is borrowed from the caller's stack**, so sharing it allocates nothing. That is one
  `unsafe` (a lifetime erased) in the one crate all three kernels share, on one rule: `run` is not
  left, by return or by unwinding, until no processor is inside the job and none can enter it.
* **Rows and heads.** A matrix product is cut by rows, the final choice of a token by rows (the
  first of equal largest values still wins), and attention by heads. Each depends on no other and
  every sum is an exact integer, so who computes one changes nothing: same tokens, same clamps.
  A part is at least `MIN_PART_WEIGHTS` (16,384) multiplications; a smaller product stays whole.
* **They sleep between prompts.** A member that finds nothing to do for 20,000 looks sleeps: WFE
  ended by SEV on aarch64, WFI ended by an SBI IPI on RISC-V, HLT ended by a fixed LAPIC IPI on
  x86-64. Each looks once more after announcing it is asleep, in the order that cannot lose a wake.
* **A dead processor is said, not hung on.** A part taken and not finished in 60 seconds stops the
  machine by name (exit 1240). It cannot be recomputed instead: whoever took it still borrows it.
* **The mode checks its crew.** Before the prompt, every processor must stand in one job at the same
  moment (`Crew::muster`); one that cannot leaves the model to the boot processor and is reported.
  The mode prints how many compute, and each answer how many parts the others did.
* **aarch64 runs its SMP suite before its device suites**, as RISC-V and x86-64 already did.

## Evidence

* **Host.** `tests/crew.rs`: every part done exactly once and before `run` returns (0 to 7 members,
  2,000 jobs each on a frame that is gone after it); the whole crew in one job at once; a crew that
  never wakes leaves the work to the caller; a sleeping crew is woken; a job inside a job; a panic
  in the caller's part waits for the others. `tests/infer.rs`: the 260K and 15M models give the same
  digest, tokens and clamps with 1, 3 and 6 members, allocating nothing; a tie goes to the first row.
* **Boot suite.** Family `infer` 17 -> 18: every started processor stands in one job at once, and
  the fixture, with every product cut however small, gives one processor's tokens and clamps in
  `F16`, `Q8_0` and `Q4_0`, allocating nothing. Conformance 450 -> 451.
* **Live.** `scripts/infer-e2e.sh`, all 13 legs PASS (2026-12-22), now requiring all four processors
  on every machine that answers on its serial line and parts done by the others on the 15M model.
  A digest alone would not have noticed a crew that never came.
* **Speed.** The 15M model's whole answer (5 + 123 tokens, digest `a8c78506...`), the same kernel
  given 1, 2, 4 and 8 processors, middle of three runs, QEMU 11.1 TCG on an M4 Max:

  | | 1 | 2 | 4 | 8 |
  |---|---|---|---|---|
  | aarch64, on blocks | 6494 ms | 3442 ms | 1895 ms | 1169 ms |
  | RISC-V, on blocks | 5835 ms | 3050 ms | 1740 ms | 1074 ms |
  | x86-64, decoded | 3795 ms | 2458 ms | 1415 ms | 996 ms |

  On the host itself, in microseconds a token at 1 / 2 / 4 / 8 threads: 5577 / 2905 / 1684 / 1043 on
  blocks and 957 / 544 / 434 / 397 decoded.

## What not

* **Not linear, and least so for a decoded model.** On the host the decoded 15M model gains 2.2x
  from four threads and almost nothing past that. One thread already reads its 61 MB of weights
  every millisecond, so memory is the likely limit; that was not measured on its own.
* **Nothing for a small model.** The 260K model's products are mostly below the size worth
  handing over: 107 us a token on one host thread, 88 to 105 on more.
* **Not a claim about hardware**, llama.cpp or Linux: the kernels' figures are an emulator's.
* **Not the released package.** Its machines are given one processor (`numvcpus = "1"`), and this
  wave does not change that.
* **No guard under a secondary's stack**, as before. Every one of the 29 encodings' row product was
  run on every secondary of the aarch64 and RISC-V debug kernels: at most 4,168 of its 16,384 bytes
  were used. x86-64 was not measured.
* **Not SIMD**, and loading a model is still one processor's work.
* **Not general.** One job at a time; nothing but the engine uses the crew.
