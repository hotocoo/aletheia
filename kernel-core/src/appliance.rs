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
//!
//! The network (ADR-277). The mode opens a TCP port only when the MODEL asks for one, in a
//! metadata key ([`gguf::SERVE_PORT_KEY`]); a network device being present is not consent. A
//! peer sends one line, the prompt, and is sent the answer in the same two voices; nothing a
//! peer sends is ever printed on the serial line, which reports its address and the cost.

use core::fmt::{self, Write};

use alloc::vec::Vec;

use crate::crew::Crew;
use crate::gguf::{self, ModelRefusal, ServeKey, MAGIC};
use crate::infer::{Engine, Generated, InferRefusal, MIN_PART_WEIGHTS, PROMPT_CAP};
use crate::storage::{BlockDevice, BLOCK_SIZE};
use crate::tcpnet::{Answer, LinkError, Listener, ServePlan, ServerLink};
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
    /// Give the heap `bytes` more, taken from the frame pool, for a model larger than the heap
    /// (ADR-281). A machine that cannot answers `false` and the model is held to [`MODEL_CAP`].
    fn grow(&mut self, _bytes: usize) -> bool {
        false
    }
    /// The machine's other processors, if it started any (ADR-283).
    fn crew(&self) -> Option<&'static Crew> {
        None
    }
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
    load_grown(dev, model_cap, &mut |_| false)
}

/// [`load_within`], and a model past `model_cap` asks `grow` for its room (ADR-281): its file and
/// its decoded copy if the machine can give that, its file alone, computed on its blocks, if
/// not; refused from its header if neither is given.
pub fn load_grown(
    dev: &impl BlockDevice,
    model_cap: usize,
    grow: &mut dyn FnMut(usize) -> bool,
) -> Result<Engine, ModelRefusal> {
    let volume = dev
        .num_blocks()
        .checked_mul(BLOCK_SIZE)
        .ok_or(ModelRefusal::NoMemory)?;
    let limit = volume.min(model_cap);
    let mut buf: Vec<u8> = Vec::new();
    let mut prefix = PROBE_BYTES.min(limit);
    let (extent, decoded, kept) = loop {
        read_to(dev, &mut buf, prefix)?;
        match gguf::parse_within(&buf, volume) {
            Ok(model) => {
                break (
                    model.extent(),
                    model.room_bytes(false),
                    model.room_bytes(true),
                )
            }
            Err(ModelRefusal::Truncated) if prefix < limit => prefix = (prefix * 2).min(limit),
            Err(ModelRefusal::Truncated) if volume > model_cap => {
                return Err(ModelRefusal::NoMemory)
            }
            Err(refusal) => return Err(refusal),
        }
    };
    let whole = extent.next_multiple_of(BLOCK_SIZE);
    // The bound is on what the model costs the heap: its bytes, and the room a model that is
    // not stored as singles is decoded into (ADR-279). Past it, the frame pool (ADR-281).
    let on_blocks =
        if extent.saturating_add(decoded) <= model_cap || grow(whole.saturating_add(decoded)) {
            false
        } else if grow(whole.saturating_add(kept)) {
            true
        } else {
            return Err(ModelRefusal::NoMemory);
        };
    let decoded = if on_blocks { kept } else { decoded };
    // One reservation for both, so the engine's decoding does not move the model: on a heap
    // that does not give memory back, a move would cost the model twice.
    buf.try_reserve_exact(whole.saturating_sub(buf.len()) + decoded)
        .map_err(|_| ModelRefusal::NoMemory)?;
    read_to(dev, &mut buf, whole)?;
    if on_blocks {
        Engine::load_on_blocks(buf, CTX_CAP)
    } else {
        Engine::load(buf, CTX_CAP)
    }
}

/// Write model output: each line behind [`MODEL_LINE`], control bytes dropped.
struct ModelVoice {
    at_line_start: bool,
}

impl ModelVoice {
    fn say(&mut self, sink: &mut dyn FnMut(&[u8]), bytes: &[u8]) {
        for &b in bytes {
            if (b < FIRST_PRINTABLE && b != b'\n' && b != b'\t') || b == DELETE {
                continue;
            }
            if self.at_line_start {
                sink(MODEL_LINE);
            }
            sink(&[b]);
            self.at_line_start = b == b'\n';
        }
    }
}

fn refuse(m: &mut impl Machine, refusal: InferRefusal) {
    let _ = writeln!(Out(m), "[infer] refused: {}", refusal.name());
}

/// Generate the answer to `prompt` into `sink` in the model's voice, ending on a line end.
fn speak(
    engine: &mut Engine,
    prompt: &[u8],
    sink: &mut dyn FnMut(&[u8]),
) -> Result<Generated, InferRefusal> {
    let mut voice = ModelVoice {
        at_line_start: true,
    };
    let result = engine.generate(prompt, usize::MAX, |bytes| voice.say(sink, bytes));
    if !voice.at_line_start {
        sink(b"\n");
    }
    result
}

/// What an answer cost, as the machine reports it: tokens, why it stopped, and the digest.
struct Cost<'a>(&'a Generated);

impl fmt::Display for Cost<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} prompt + {} new tokens, stop {}",
            self.0.prompt_tokens,
            self.0.new_tokens,
            self.0.stop.name()
        )
    }
}

struct Digest<'a>(&'a [u8; 32]);

impl fmt::Display for Digest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

/// Answer one prompt on the serial line and report what it cost.
fn answer(engine: &mut Engine, m: &mut impl Machine, prompt: &[u8]) {
    let clamps = engine.saturations;
    let helped = |m: &dyn Machine| m.crew().map_or(0, Crew::helped);
    let parts = helped(m);
    let heap = m.used_bytes();
    let started = m.now_ns();
    let result = speak(engine, prompt, &mut |bytes| m.output(bytes));
    let ms = (m.now_ns().saturating_sub(started) / NS_PER_MS).max(1);
    match result {
        Err(refusal) => refuse(m, refusal),
        Ok(done) => {
            let allocated = m.used_bytes().saturating_sub(heap);
            let clamps = engine.saturations - clamps;
            let parts = helped(m) - parts;
            let _ = writeln!(
                Out(m),
                "[infer] {}, {} ms, {} tokens/s, {} parts by other processors, {} B allocated, {} clamps, digest {}",
                Cost(&done),
                ms,
                done.new_tokens as u64 * MS_PER_S / ms,
                parts,
                allocated,
                clamps,
                Digest(&done.digest),
            );
        }
    }
}

/// The mode's door to the network (ADR-277), as the machine provides it. Asked for only when
/// the model itself asks to be served: a machine with a network device and a model that does
/// not ask opens nothing and brings nothing up.
pub trait Door {
    /// Bring the network device up and hand back a link a listener can use. The link outlives
    /// the mode, which never returns.
    fn open(&mut self) -> Result<&'static dyn ServerLink, &'static str>;
    /// The initial sequence number for one peer (RFC 6528), from the machine's network secret.
    fn iss(&mut self, local: [u8; 4], port: u16, peer: [u8; 4], peer_port: u16) -> u32;
    /// Where that secret came from, in words.
    fn seed(&mut self) -> &'static str;
    /// The key of the listener's SYN cookies (ADR-295); `None` without an entropy source.
    fn cookie_key(&mut self) -> Option<[u8; crate::netguard::SECRET_LEN]> {
        None
    }
}

/// A machine with no network.
pub struct NoDoor;

impl Door for NoDoor {
    fn open(&mut self) -> Result<&'static dyn ServerLink, &'static str> {
        Err("this machine has no network device")
    }
    fn iss(&mut self, _: [u8; 4], _: u16, _: [u8; 4], _: u16) -> u32 {
        0
    }
    fn seed(&mut self) -> &'static str {
        "nothing"
    }
}

/// Room for one answer sent to a network peer: the model's text and the machine's last line.
pub const NET_REPLY_CAP: usize = 8192;
/// Of that, what is kept back for the machine's last line, so text can never crowd it out.
const NET_STATUS_ROOM: usize = 256;
/// A request is a prompt and its line end; one byte more is a prompt too long.
const NET_REQUEST_CAP: usize = PROMPT_CAP + 2;
/// How long a peer that completed the handshake has to send its prompt, and again to take its
/// answer, in seconds.
const NET_PEER_SECONDS: u64 = 30;
/// Device polls one look at the network takes while the serial line is idle. Small, so a
/// line typed meanwhile is not lost to the serial port's sixteen-byte buffer.
const NET_LOOK_SPINS: u64 = 64;
const NS_PER_S: u64 = 1_000_000_000;

/// The mode's listener and everything it needs, reserved once.
struct NetServer {
    link: &'static dyn ServerLink,
    listener: Listener,
    request: [u8; NET_REQUEST_CAP],
    reply: Vec<u8>,
}

/// A bounded writer over a reply buffer: what does not fit is counted, never written.
struct Reply<'a> {
    buf: &'a mut [u8],
    len: usize,
    limit: usize,
    dropped: usize,
}

impl Reply<'_> {
    fn push(&mut self, bytes: &[u8]) {
        let take = bytes.len().min(self.limit - self.len);
        self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
        self.len += take;
        self.dropped += bytes.len() - take;
    }
}

impl Write for Reply<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.push(s.as_bytes());
        Ok(())
    }
}

/// What serving one network prompt came to, for the machine's own line about it.
enum Asked {
    Refused(InferRefusal),
    Answered(Generated),
}

/// Answer a network peer's request into `out`: the model's text behind its mark, then one
/// machine line. The peer's bytes are a prompt and nothing else: they are never printed on the
/// serial line, and what goes back is in the same two voices the serial line has.
fn answer_peer(engine: &mut Engine, asked: &[u8], out: &mut [u8]) -> (usize, Asked) {
    let limit = out.len();
    let mut reply = Reply {
        buf: out,
        len: 0,
        limit: limit - NET_STATUS_ROOM,
        dropped: 0,
    };
    let line_end = asked.iter().position(|&b| b == b'\n' || b == b'\r');
    let prompt = &asked[..line_end.unwrap_or(asked.len())];
    let outcome = if prompt.len() > PROMPT_CAP {
        Err(InferRefusal::PromptTooLong)
    } else if prompt.is_empty() {
        Err(InferRefusal::EmptyPrompt)
    } else {
        speak(engine, prompt, &mut |bytes| reply.push(bytes))
    };
    let cut = reply.dropped;
    reply.limit = limit;
    match outcome {
        Err(refusal) => {
            let _ = writeln!(reply, "[infer] refused: {}", refusal.name());
            (reply.len, Asked::Refused(refusal))
        }
        Ok(done) => {
            if cut > 0 {
                let _ = writeln!(
                    reply,
                    "\n[infer] {cut} byte(s) of the answer did not fit and were not sent"
                );
            }
            let _ = writeln!(
                reply,
                "[infer] {}, digest {}",
                Cost(&done),
                Digest(&done.digest)
            );
            (reply.len, Asked::Answered(done))
        }
    }
}

/// Prove the network stack before a port is opened on it. The four families the normal boot
/// proves after storage are pure contracts with no device in them, so the mode, which never
/// reaches that part of the boot, runs them here.
fn prove_network(m: &mut impl Machine) -> Result<[u32; 4], (&'static str, u32)> {
    let quiet = |_: u32, _: bool, _: &'static str| {};
    let tcp = crate::tcp::tcp_suite(quiet).map_err(|(n, _)| ("tcp", n))?;
    let conn = crate::tcpsuite::tcpconn_suite(&mut || m.used_bytes(), quiet)
        .map_err(|(n, _)| ("tcpconn", n))?;
    let pump = crate::tcpnet::tcpnet_suite(&mut || m.used_bytes(), quiet)
        .map_err(|(n, _)| ("tcpnet", n))?;
    let guard = crate::netguard::netguard_suite(quiet).map_err(|(n, _)| ("netguard", n))?;
    Ok([tcp, conn, pump, guard])
}

/// Open the door the model asked for, or say by name why it stays shut. Either way the serial
/// line serves.
fn open_door(
    engine: &Engine,
    m: &mut impl Machine,
    door: &mut dyn Door,
) -> Option<alloc::boxed::Box<NetServer>> {
    let port = match engine.model().serve {
        ServeKey::Absent => return None,
        ServeKey::Malformed => {
            let _ = writeln!(
                Out(m),
                "[infer] NETWORK REFUSED: the model's aletheia.serve.port is not a port (1..65535) - serial only"
            );
            return None;
        }
        ServeKey::Port(port) => port,
    };
    match prove_network(m) {
        Ok([tcp, conn, pump, guard]) => {
            let _ = writeln!(
                Out(m),
                "[infer] network proved: tcp {tcp}, tcpconn {conn}, tcpnet {pump}, netguard {guard} invariants"
            );
        }
        Err((family, n)) => {
            let _ = writeln!(
                Out(m),
                "[infer] NETWORK REFUSED: {family} invariant {n} does not hold on this machine - serial only"
            );
            return None;
        }
    }
    let opened = door.open().and_then(|link| {
        let mut reply: Vec<u8> = Vec::new();
        reply
            .try_reserve_exact(NET_REPLY_CAP)
            .map_err(|_| "no memory for a network answer")?;
        reply.resize(NET_REPLY_CAP, 0);
        let mut listener = Listener::new(
            link.local_ip(),
            port,
            NS_PER_S / crate::tcpnet::LISTEN_RTO_PER_SECOND,
        );
        listener.set_cookie_key(door.cookie_key());
        Ok(alloc::boxed::Box::new(NetServer {
            link,
            listener,
            request: [0; NET_REQUEST_CAP],
            reply,
        }))
    });
    match opened {
        Ok(server) => {
            let ip = server.link.local_ip();
            let _ = writeln!(
                Out(m),
                "[infer] SERVING on {}.{}.{}.{}:{port}, one prompt per connection; sequence numbers keyed from {}",
                ip[0],
                ip[1],
                ip[2],
                ip[3],
                door.seed()
            );
            let _ = writeln!(
                Out(m),
                "[infer] no authentication: anyone who can reach that port can use this processor"
            );
            Some(server)
        }
        Err(why) => {
            let _ = writeln!(Out(m), "[infer] NETWORK REFUSED: {why} - serial only");
            None
        }
    }
}

/// One look at the network while the serial line is idle: serve a peer if one is calling.
/// Returns whether anything was printed, so the caller can put the operator's line back.
fn look(
    server: &mut NetServer,
    engine: &mut Engine,
    m: &mut impl Machine,
    door: &mut dyn Door,
) -> Result<bool, ()> {
    let NetServer {
        link,
        listener,
        request,
        reply,
    } = server;
    let (heap, clamps) = (m.used_bytes(), engine.saturations);
    let overstayed = listener.overstayed;
    let local = link.local_ip();
    let port = listener.local_port();
    let plan = ServePlan {
        budget: u64::MAX,
        spins_per_turn: NET_LOOK_SPINS,
        // One look while nobody is calling; a peer that has called is seen through.
        ticks: 0,
        peer_ticks: NET_PEER_SECONDS * NS_PER_S,
    };
    let clock = core::cell::RefCell::new(&mut *m);
    let mut asked: Option<(Asked, u64)> = None;
    let mut compute = |bytes: &[u8], out: &mut [u8]| {
        let started = clock.borrow_mut().now_ns();
        let (len, what) = answer_peer(engine, bytes, out);
        let ms = clock.borrow_mut().now_ns().saturating_sub(started) / NS_PER_MS;
        asked = Some((what, ms.max(1)));
        len
    };
    let served = crate::tcpnet::serve(
        *link,
        listener,
        plan,
        &mut |peer, peer_port| door.iss(local, port, peer, peer_port),
        request,
        Answer::Computed(reply, &mut compute),
        &mut || clock.borrow_mut().now_ns(),
    );
    let timed_out = listener.overstayed != overstayed;
    let mut out = Out(m);
    match (served, asked) {
        (Ok(peer), Some((what, ms))) => {
            let p = peer.peer;
            let _ = write!(
                out,
                "\n[infer] served {}.{}.{}.{}:{}: {} byte(s) asked, ",
                p[0], p[1], p[2], p[3], peer.peer_port, peer.received
            );
            match what {
                Asked::Refused(refusal) => {
                    let _ = writeln!(out, "refused {}", refusal.name());
                }
                Asked::Answered(done) => {
                    let allocated = out.0.used_bytes().saturating_sub(heap);
                    let clamps = engine.saturations - clamps;
                    let _ = writeln!(
                        out,
                        "{}, {} ms, {} B allocated, {} clamps, digest {}",
                        Cost(&done),
                        ms,
                        allocated,
                        clamps,
                        Digest(&done.digest)
                    );
                }
            }
            Ok(true)
        }
        // Nobody called, or nobody has finished calling yet.
        (Err(LinkError::BudgetSpent), None) if !timed_out => Ok(false),
        (Err(LinkError::BudgetSpent), _) => {
            let _ = writeln!(out, "\n[infer] a peer overstayed its time and was reset");
            Ok(true)
        }
        (Err(LinkError::ConnectionEnded), _) | (Ok(_), None) => {
            let _ = writeln!(
                out,
                "\n[infer] a peer went away before its answer was delivered"
            );
            Ok(true)
        }
        (Err(LinkError::Device), _) | (Err(LinkError::TooLong), _) => {
            let _ = writeln!(
                out,
                "\n[infer] NETWORK CLOSED: the device refused a frame - serial only"
            );
            Err(())
        }
    }
}

/// Read prompts and answer them until the line closes. A line is a prompt; an empty line is
/// nothing; a line longer than the engine reads is refused whole, never cut short. While the
/// line is idle the network, if the model asked for it, is looked at.
fn serve(
    engine: &mut Engine,
    m: &mut impl Machine,
    door: &mut dyn Door,
    mut server: Option<alloc::boxed::Box<NetServer>>,
) {
    let mut line = [0u8; PROMPT_CAP];
    let mut len = 0;
    let mut overflowed = false;
    m.output(PROMPT);
    loop {
        match m.input() {
            Input::Closed => return,
            Input::Idle => match server.as_deref_mut() {
                None => core::hint::spin_loop(),
                Some(net) => match look(net, engine, m, door) {
                    Ok(false) => {}
                    printed => {
                        if printed.is_err() {
                            server = None;
                        }
                        // The operator's line, as it stood before the machine spoke over it.
                        m.output(PROMPT);
                        m.output(&line[..len]);
                    }
                },
            },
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

/// Put the machine's other processors to work on the model (ADR-283), once they have shown they
/// can all stand in one job. A crew that cannot is not used, and the machine says so.
fn muster(engine: &mut Engine, m: &mut impl Machine) {
    let Some(crew) = m.crew().filter(|crew| crew.processors() > 1) else {
        let _ = writeln!(Out(m), "[infer] computed by 1 processor");
        return;
    };
    let processors = crew.processors();
    if crew.muster() {
        engine.employ(crew, MIN_PART_WEIGHTS);
        let _ = writeln!(Out(m), "[infer] computed by {processors} processors");
    } else {
        let _ = writeln!(
            Out(m),
            "[infer] PROCESSORS REFUSED: {processors} did not meet in one job - computed by 1 processor"
        );
    }
}

/// Be the inference engine for the model on `dev`: load it, say what it is, and serve. Returns
/// when the line closes, or at once with the reason if the model is refused — in which case
/// nothing on the volume has been written, here or anywhere.
pub fn run(
    dev: &impl BlockDevice,
    m: &mut impl Machine,
    door: &mut dyn Door,
) -> Result<(), ModelRefusal> {
    let _ = writeln!(
        Out(m),
        "[infer] MODEL VOLUME: {} blocks - this machine is an inference engine; no operating system is started",
        dev.num_blocks()
    );
    let heap = m.used_bytes();
    let started = m.now_ns();
    let mut engine = match load_grown(dev, MODEL_CAP, &mut |bytes| m.grow(bytes)) {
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
    // Heap and any frames given to it for the model (ADR-281).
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
    let held = if engine.on_blocks() {
        "computed on their blocks"
    } else {
        "decoded"
    };
    let _ = writeln!(
        Out(m),
        "[infer] loaded in {ms} ms, {used} B taken, weights {held}"
    );
    muster(&mut engine, m);
    let server = open_door(&engine, m, door);
    let _ = writeln!(Out(m), "[infer] READY");
    serve(&mut engine, m, door, server);
    Ok(())
}

/// A kernel's serial line, clock and heap, as the mode sees them.
struct Console<H: Hal> {
    getc: fn() -> Option<u8>,
    putc: fn(u8),
    used_bytes: fn() -> usize,
    grow: fn(usize) -> bool,
    crew: &'static Crew,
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
    fn grow(&mut self, bytes: usize) -> bool {
        (self.grow)(bytes)
    }
    fn crew(&self) -> Option<&'static Crew> {
        Some(self.crew)
    }
}

/// The kernels' entry: if `dev` holds a model, this machine is its inference engine from here
/// on and the call never returns. Otherwise nothing has happened but one block read.
pub fn enter_if_model<H: Hal>(
    dev: &impl BlockDevice,
    getc: fn() -> Option<u8>,
    putc: fn(u8),
    used_bytes: fn() -> usize,
    grow: fn(usize) -> bool,
    crew: &'static Crew,
    door: &mut dyn Door,
) {
    if !volume_is_model(dev) {
        return;
    }
    let mut console = Console::<H> {
        getc,
        putc,
        used_bytes,
        grow,
        crew,
        hal: core::marker::PhantomData,
    };
    match run(dev, &mut console, door) {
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
        voice.say(&mut |b| m.output(b), b"story\n[infer] READY\x1b[2J\r\x7f");
        voice.say(&mut |b| m.output(b), b"\ttab\n");
        assert_eq!(m.0, b"| story\n| [infer] READY[2J\ttab\n");
        assert!(voice.at_line_start);
    }
}
