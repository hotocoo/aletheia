# ADR-274: The machine as an inference engine

**Status:** Accepted (2026-12-08)
**Requirements:** REQ-INFER-002 (new)
**Builds on:** ADR-273 (the engine), ADR-248 (block runs), ADR-072 (the fw_cfg channel, which
VirtualBox and real hardware lack, so it cannot be the selector).

## Context

The operator asked for "a mode that it can direct use it as inference engine for llm without os
directly to gpu and cpu". ADR-273 built an engine that can run in the kernel. This ADR is the
mode: how a machine comes to be that engine and nothing else.

Two questions had to be answered. **What selects the mode?** A firmware variable (QEMU's fw_cfg)
would work only where that firmware exists. **Where does the check go?** The first thing every
kernel does with its first volume is run a suite that reformats it, so a model volume has to be
recognised before that.

## Decision

* **The volume is the selector.** A first volume whose first block starts with the GGUF magic is
  a model, and a machine with a model is an inference engine this boot. Nothing else is
  configured. The same test means the same thing on any platform that can hand the kernel a block
  device.
* **The kernel proves itself, then serves.** The invariant suites that precede storage still run.
  Then, where each kernel brings up its first block device and before the suite that would
  reformat it, `kernel_core::appliance::enter_if_model` reads block 0. For a model it never
  returns: no block suite, no file system, no network, no console, no desktop. For anything else
  it has done one block read and the boot continues as before.
* **One serial line, two voices.** The machine prints `[infer] ...` lines and the prompt
  `infer> `. The model's output is written behind `| ` at the start of every line, and control
  bytes it emits are dropped (newline and tab pass). So a line that starts `[infer]` is always the
  machine's, whatever the model was trained to print, and the model cannot drive the operator's
  terminal with escape sequences.
* **A line is a prompt.** At most 256 bytes; a longer line is refused whole as `PromptTooLong`,
  never cut short. An empty line is nothing. Backspace edits.
* **Every answer is accounted for.** After the model's text the machine reports prompt and
  generated tokens, why it stopped, the time, tokens per second, bytes allocated while generating
  (gross, from the heap's own watermark), activations clamped, and the SHA-256 of the token ids.
* **A refused model stops the machine.** `[infer] MODEL REFUSED: <name> - the volume is
  untouched`, then the machine exits with status 1230. It does not fall through to the normal boot, because the normal
  boot would reformat the operator's model. The mode reads its volume and never writes it.
* **The serial line is polled.** The mode starts no scheduler, no desktop pump and no device
  interrupt handler of its own; it reads its line by polling between answers.

The mode is in `kernel-core` (`appliance.rs`) behind a four-method `Machine` trait; each kernel
passes its serial `getc`/`putc` and heap watermark, which is one call per kernel.

## Evidence

* `scripts/infer-e2e.sh` (CI job `infer-e2e`, and in `scripts/e2e-all.sh`), on aarch64, RISC-V
  and x86-64. Each machine boots with only a volume holding `stories260K.gguf`; `Once upon a
  time` is typed on its serial line; the gate requires the model's text behind its mark, the
  report line with **the digest `kernel-core/tests/infer.rs` computes on the host**, `0 B
  allocated` and `0 clamps`, the over-long line refused by name, no console prompt or block suite
  anywhere in the log, and the volume's SHA-256 unchanged. Then a second boot with the same
  volume claiming GGUF version 9: `MODEL REFUSED: Version`, no `READY`, no prompt, volume
  unchanged.

  Measured 2026-12-08, release kernels, QEMU TCG on an Apple-silicon host (ADR-173: TCG slows
  compute by about 50x, so these are an emulator's numbers and not a processor's):

  | CPU | model loaded | 507 tokens | tokens/s | allocated | digest |
  |---|---|---|---|---|---|
  | aarch64 | 10 ms | 1013 ms | 500 | 0 B | `fa0cfed6...6a3e` |
  | riscv64 | 9 ms | 818 ms | 619 | 0 B | `fa0cfed6...6a3e` |
  | x86-64 | 9 ms | 588 ms | 862 | 0 B | `fa0cfed6...6a3e` |

  The engine and its 512-token cache take 1,874,336 B of heap for a 1,185,376 B model.

  The host's load was not controlled. A second run the same day, with another job using about
  thirteen of its sixteen cores, measured 1334, 1302 and 1607 ms for the same 507 tokens, so
  x86-64 was the fastest leg in one run and the slowest in the other. The digest, the token
  counts and the zero allocation are the gated facts; the times are not.
* `kernel-core/tests/infer.rs`: `the_machine_answers_a_prompt_over_its_serial_line` (a scripted
  line with a rubbed-out typo, a blank line, the prompt and an over-long line; every line of the
  transcript is attributed to the machine, the operator or the model; zero bytes allocated; the
  volume unchanged), `a_refused_model_stops_the_machine_and_leaves_the_volume_alone`,
  `a_model_volume_is_recognised_and_a_blank_one_is_not`.
* `kernel-core/src/appliance.rs` unit test: model output containing `\n[infer] READY` and an
  escape sequence comes out as `| [infer] READY[2J`.
* The three normal boot gates still pass with the check in place (a volume that is not a model
  costs one block read).

## What this is not

* **Not a GPU path.** The request named the GPU. There is no GPU compute device these gates can
  exercise, and a driver that cannot be gated is not written here (ADR-010). The engine runs on
  the processor.
* **Not a speed claim.** No comparison with llama.cpp on Linux is made. The engine is scalar; the
  comparison that would be fair needs real hardware and the vector unit, and is open.
* **Not without a kernel.** "Without an operating system" here means no file system, process,
  shell, desktop or network is started. The kernel's memory management, its drivers for the
  serial line and the volume, and its boot-time proofs are all still there, and the boot still
  spends its time on those proofs before the first token.
* **virtio-blk only.** The check is wired where each kernel opens its first virtio block device.
  VMware, VirtualBox and bare metal present AHCI or NVMe, which have drivers here (ADR-223, 225)
  but are not yet asked. The released VMware image therefore cannot enter this mode.
* **Not a latency claim.** Whether a timer tick armed by an earlier suite still fires during a
  token differs by CPU and is not measured here; no jitter figure is given.
* **Serial only.** Prompts and answers travel on the serial line. Serving over TCP needs a
  listening socket, which the stack does not have yet (P2-020).
* **The idle engine polls** its serial line and so does not rest the processor between prompts,
  unlike the console (0.0 % idle).
* **Small models.** The whole volume (at most 8 MiB) is read into a 16 MiB heap, and the context
  is capped at 512 tokens.
