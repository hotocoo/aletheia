//! The machine as an inference engine (ADR-274).
//!
//! A machine whose first volume starts with the GGUF magic is not an operating system this
//! boot: once the kernel has proved its own invariants it loads the model, and from then on
//! it does one thing — read a prompt from the serial line, write the model's answer back. No
//! file system is mounted and no shell, desktop or network is started.
//!
//! The selector is the volume's own content, not a firmware variable, so it means the same
//! on every platform that can hand the kernel a block device. Each kernel asks every block
//! device it opens - virtio-blk, NVMe, each AHCI disk - before the suite that would write it. This module is that mode with
//! the machine abstracted away ([`Machine`]): each kernel supplies its serial line, clock and
//! heap, and the host tests supply a script.
//!
//! The serial line carries two voices, and they cannot be confused: every line of MODEL
//! output is written behind [`MODEL_LINE`], and control bytes the model emits are dropped, so
//! a line that starts with `[infer]` is always the machine's own.

use core::fmt::{self, Write};

use alloc::vec::Vec;

use crate::gguf::{self, ModelRefusal, MAGIC};
use crate::infer::{Engine, InferRefusal, PROMPT_CAP};
use crate::storage::{BlockDevice, BLOCK_SIZE};
use crate::Hal;

/// Largest context the mode allocates a key/value cache for. A model with a longer one runs
/// with this much.
// shortcut: one fixed cap sized for the kernels' 16 MiB heaps, size it from free memory when
// models larger than a few megabytes are loaded.
pub const CTX_CAP: usize = 512;
/// Largest model the mode loads, in bytes. The model is held in the heap, whatever the size
/// of the volume it sits at the start of.
// shortcut: one fixed cap sized for the kernels' 16 MiB heaps, map the model from frames when
// larger ones are loaded.
pub const MODEL_CAP: usize = 8 * 1024 * 1024;
/// Bytes of the volume read first, in search of the model's whole header. Doubled until the
/// header fits: a vocabulary alone can be several times this.
pub const PROBE_BYTES: usize = 64 * 1024;
/// What the machine writes when it is ready for a prompt.
pub const PROMPT: &[u8] = b"infer> ";
/// What every line of model output is written behind.
pub const MODEL_LINE: &[u8] = b"| ";

/// Exit status of a machine whose model volume was refused.
pub const EXIT_MODEL_REFUSED: i32 = 1230;

const NS_PER_MS: u64 = 1_000_000;
const MS_PER_S: u64 = 1000;
const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;
/// Erases the character a backspace removed: back, blank, back.
const RUB_OUT: &[u8] = b"\x08 \x08";
/// Bytes below this are control bytes. A model that emitted one could drive the operator's
/// terminal; only the newline and the tab pass.
const FIRST_PRINTABLE: u8 = 0x20;

/// What the serial line holds right now.
pub enum Input {
    Byte(u8),
    /// Nothing has arrived yet.
    Idle,
    /// Nothing will ever arrive. A real serial line never says this; a scripted one does.
    Closed,
}

/// What the mode needs from the machine it runs on.
pub trait Machine {
    fn input(&mut self) -> Input;
    fn output(&mut self, bytes: &[u8]);
    fn now_ns(&mut self) -> u64;
    /// The heap's gross watermark, for the per-answer allocation figure.
    fn used_bytes(&mut self) -> usize;
}

struct Out<'a, M: Machine>(&'a mut M);

impl<M: Machine> Write for Out<'_, M> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0.output(s.as_bytes());
        Ok(())
    }
}

/// Whether `dev` holds a model: its first block starts with the GGUF magic.
pub fn volume_is_model(dev: &impl BlockDevice) -> bool {
    let mut block = [0u8; BLOCK_SIZE];
    dev.num_blocks() > 0 && dev.read_block(0, &mut block).is_ok() && block.starts_with(MAGIC)
}

/// Extend `buf` to the first `bytes` bytes of `dev`. `bytes` is a whole number of blocks.
fn read_to(dev: &impl BlockDevice, buf: &mut Vec<u8>, bytes: usize) -> Result<(), ModelRefusal> {
    let have = buf.len();
    if bytes <= have {
        return Ok(());
    }
    buf.try_reserve_exact(bytes - have)
        .map_err(|_| ModelRefusal::NoMemory)?;
    buf.resize(bytes, 0);
    dev.read_run(have / BLOCK_SIZE, &mut buf[have..])
        .map_err(|_| ModelRefusal::Unreadable)
}

/// Read the model at the start of `dev` and make it runnable. Only the model is read: its
/// header first, in a prefix that doubles until the header fits, then as many blocks as the
/// header says the tensors reach. The rest of the volume is never looked at.
pub fn load(dev: &impl BlockDevice) -> Result<Engine, ModelRefusal> {
    load_within(dev, MODEL_CAP)
}

/// [`load`] with the largest model accepted given, so the bound can be met by a small file.
pub fn load_within(dev: &impl BlockDevice, model_cap: usize) -> Result<Engine, ModelRefusal> {
    let volume = dev
        .num_blocks()
        .checked_mul(BLOCK_SIZE)
        .ok_or(ModelRefusal::NoMemory)?;
    let limit = volume.min(model_cap);
    let mut buf: Vec<u8> = Vec::new();
    let mut prefix = PROBE_BYTES.min(limit);
    let extent = loop {
        read_to(dev, &mut buf, prefix)?;
        match gguf::parse_within(&buf, volume) {
            Ok(model) => break model.extent(),
            Err(ModelRefusal::Truncated) if prefix < limit => prefix = (prefix * 2).min(limit),
            Err(ModelRefusal::Truncated) if volume > model_cap => {
                return Err(ModelRefusal::NoMemory)
            }
            Err(refusal) => return Err(refusal),
        }
    };
    if extent > model_cap {
        return Err(ModelRefusal::NoMemory);
    }
    read_to(dev, &mut buf, extent.next_multiple_of(BLOCK_SIZE))?;
    Engine::load(buf, CTX_CAP)
}

/// Write model output: each line behind [`MODEL_LINE`], control bytes dropped.
struct ModelVoice {
    at_line_start: bool,
}

impl ModelVoice {
    fn say(&mut self, m: &mut impl Machine, bytes: &[u8]) {
        for &b in bytes {
            if (b < FIRST_PRINTABLE && b != b'\n' && b != b'\t') || b == DELETE {
                continue;
            }
            if self.at_line_start {
                m.output(MODEL_LINE);
            }
            m.output(&[b]);
            self.at_line_start = b == b'\n';
        }
    }
}

fn refuse(m: &mut impl Machine, refusal: InferRefusal) {
    let _ = writeln!(Out(m), "[infer] refused: {}", refusal.name());
}

/// Answer one prompt and report what it cost.
fn answer(engine: &mut Engine, m: &mut impl Machine, prompt: &[u8]) {
    let clamps = engine.saturations;
    let heap = m.used_bytes();
    let started = m.now_ns();
    let mut voice = ModelVoice {
        at_line_start: true,
    };
    let result = engine.generate(prompt, usize::MAX, |bytes| voice.say(m, bytes));
    let ms = (m.now_ns().saturating_sub(started) / NS_PER_MS).max(1);
    if !voice.at_line_start {
        m.output(b"\n");
    }
    match result {
        Err(refusal) => refuse(m, refusal),
        Ok(done) => {
            let allocated = m.used_bytes().saturating_sub(heap);
            let clamps = engine.saturations - clamps;
            let mut out = Out(m);
            let _ = write!(
                out,
                "[infer] {} prompt + {} new tokens, stop {}, {} ms, {} tokens/s, {} B allocated, {} clamps, digest ",
                done.prompt_tokens,
                done.new_tokens,
                done.stop.name(),
                ms,
                done.new_tokens as u64 * MS_PER_S / ms,
                allocated,
                clamps,
            );
            for byte in done.digest {
                let _ = write!(out, "{byte:02x}");
            }
            let _ = writeln!(out);
        }
    }
}

/// Read prompts and answer them until the line closes. A line is a prompt; an empty line is
/// nothing; a line longer than the engine reads is refused whole, never cut short.
pub fn serve(engine: &mut Engine, m: &mut impl Machine) {
    let mut line = [0u8; PROMPT_CAP];
    let mut len = 0;
    let mut overflowed = false;
    m.output(PROMPT);
    loop {
        match m.input() {
            Input::Closed => return,
            Input::Idle => core::hint::spin_loop(),
            Input::Byte(b'\r' | b'\n') => {
                if len == 0 && !overflowed {
                    continue;
                }
                m.output(b"\n");
                if overflowed {
                    refuse(m, InferRefusal::PromptTooLong);
                } else {
                    answer(engine, m, &line[..len]);
                }
                len = 0;
                overflowed = false;
                m.output(PROMPT);
            }
            Input::Byte(BACKSPACE | DELETE) => {
                if len > 0 && !overflowed {
                    len -= 1;
                    m.output(RUB_OUT);
                }
            }
            Input::Byte(b) => {
                if len < PROMPT_CAP {
                    line[len] = b;
                    len += 1;
                    m.output(&[b]);
                } else {
                    overflowed = true;
                }
            }
        }
    }
}

/// Be the inference engine for the model on `dev`: load it, say what it is, and serve. Returns
/// when the line closes, or at once with the reason if the model is refused — in which case
/// nothing on the volume has been written, here or anywhere.
pub fn run(dev: &impl BlockDevice, m: &mut impl Machine) -> Result<(), ModelRefusal> {
    let _ = writeln!(
        Out(m),
        "[infer] MODEL VOLUME: {} blocks - this machine is an inference engine; no operating system is started",
        dev.num_blocks()
    );
    let heap = m.used_bytes();
    let started = m.now_ns();
    let mut engine = match load(dev) {
        Ok(engine) => engine,
        Err(refusal) => {
            let _ = writeln!(
                Out(m),
                "[infer] MODEL REFUSED: {} - the volume is untouched",
                refusal.name()
            );
            return Err(refusal);
        }
    };
    let ms = m.now_ns().saturating_sub(started) / NS_PER_MS;
    let used = m.used_bytes().saturating_sub(heap);
    let model = engine.model();
    let _ = writeln!(
        Out(m),
        "[infer] model: llama, {} layers x {} wide, {} heads ({} key/value), vocabulary {}, context {} of {}",
        model.n_layer,
        model.n_embd,
        model.n_head,
        model.n_head_kv,
        model.vocab(),
        engine.context(),
        model.n_ctx
    );
    let _ = writeln!(Out(m), "[infer] loaded in {ms} ms, {used} B of heap");
    let _ = writeln!(Out(m), "[infer] READY");
    serve(&mut engine, m);
    Ok(())
}

/// A kernel's serial line, clock and heap, as the mode sees them.
struct Console<H: Hal> {
    getc: fn() -> Option<u8>,
    putc: fn(u8),
    used_bytes: fn() -> usize,
    hal: core::marker::PhantomData<H>,
}

impl<H: Hal> Machine for Console<H> {
    fn input(&mut self) -> Input {
        (self.getc)().map_or(Input::Idle, Input::Byte)
    }
    fn output(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                (self.putc)(b'\r');
            }
            (self.putc)(b);
        }
    }
    fn now_ns(&mut self) -> u64 {
        H::ticks_to_ns(H::timer_ticks())
    }
    fn used_bytes(&mut self) -> usize {
        (self.used_bytes)()
    }
}

/// The kernels' entry: if `dev` holds a model, this machine is its inference engine from here
/// on and the call never returns. Otherwise nothing has happened but one block read.
pub fn enter_if_model<H: Hal>(
    dev: &impl BlockDevice,
    getc: fn() -> Option<u8>,
    putc: fn(u8),
    used_bytes: fn() -> usize,
) {
    if !volume_is_model(dev) {
        return;
    }
    let mut console = Console::<H> {
        getc,
        putc,
        used_bytes,
        hal: core::marker::PhantomData,
    };
    match run(dev, &mut console) {
        Ok(()) => H::exit(0),
        Err(_) => H::exit(EXIT_MODEL_REFUSED),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Capture(Vec<u8>);

    impl Machine for Capture {
        fn input(&mut self) -> Input {
            Input::Closed
        }
        fn output(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
        fn now_ns(&mut self) -> u64 {
            0
        }
        fn used_bytes(&mut self) -> usize {
            0
        }
    }

    #[test]
    fn model_output_cannot_forge_a_machine_line_or_drive_the_terminal() {
        let mut m = Capture(Vec::new());
        let mut voice = ModelVoice {
            at_line_start: true,
        };
        voice.say(&mut m, b"story\n[infer] READY\x1b[2J\r\x7f");
        voice.say(&mut m, b"\ttab\n");
        assert_eq!(m.0, b"| story\n| [infer] READY[2J\ttab\n");
        assert!(voice.at_line_start);
    }
}
