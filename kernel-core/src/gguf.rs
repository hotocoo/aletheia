//! A bounded reader for GGUF model files (ADR-273).
//!
//! GGUF is the container llama.cpp reads: a header, a key/value metadata table, a tensor
//! directory and an aligned data section. In the inference mode this file is the only input
//! the machine takes besides the prompt, and it is parsed in the kernel, so it is read as a
//! hostile input: every count, length and offset is checked against the bytes that are
//! actually there, every refusal has a name, and nothing is allocated in proportion to a
//! number the file merely claims.
//!
//! Scope, stated: version 3, little-endian, the `llama` architecture with the `llama`
//! (SentencePiece) tokenizer, and F32 tensors. Anything else is refused by name — including a
//! tensor the engine does not know, because a model with a bias the engine silently ignored
//! would compute something its author did not train.

use alloc::vec::Vec;

/// The four bytes every GGUF file starts with. The inference mode's selector: a volume whose
/// first block starts with these is a model.
pub const MAGIC: &[u8; 4] = b"GGUF";
/// The container version this reader speaks.
pub const VERSION: u32 = 3;
/// Alignment of the data section and of every tensor in it when the file names none.
pub const DEFAULT_ALIGNMENT: usize = 32;
/// Largest alignment accepted: one storage block.
pub const MAX_ALIGNMENT: usize = 4096;
/// Most metadata keys accepted.
pub const MAX_KV: u64 = 1024;
/// Most tensors accepted.
pub const MAX_TENSORS: u64 = 4096;
/// Longest metadata key accepted, in bytes.
pub const MAX_KEY_LEN: usize = 128;
/// Longest tensor name accepted, in bytes (the GGUF specification's own limit).
pub const MAX_TENSOR_NAME: usize = 64;
/// Most dimensions a tensor may declare.
pub const MAX_DIMS: u32 = 4;
/// Most transformer blocks accepted.
pub const MAX_LAYERS: usize = 256;
/// Widest embedding accepted. The engine's overflow proof for the normalisation sum holds up
/// to this width (see `infer`).
pub const MAX_EMBD: usize = 8192;
/// Widest feed-forward layer accepted.
pub const MAX_FF: usize = 65_536;
/// Widest attention head accepted. The engine's overflow proof for the query-key product
/// holds up to this width.
pub const MAX_HEAD_DIM: usize = 1024;
/// Largest vocabulary accepted.
pub const MAX_VOCAB: usize = 1 << 20;
/// Longest token text accepted, in bytes: the engine decodes a token into a buffer this long.
pub const MAX_TOKEN_LEN: usize = 256;
/// The RoPE frequency base the engine's tables are built for. A file naming another is
/// refused.
// shortcut: only the default base, add a fixed-point logarithm when a model needs another.
pub const ROPE_FREQ_BASE_BITS: u32 = 0x461c_4000; // 10000.0f32

/// Bytes one F32 element occupies, and one weight once the engine has loaded it.
pub const ELEM_BYTES: usize = 4;

pub(crate) const T_U8: u32 = 0;
pub(crate) const T_I8: u32 = 1;
pub(crate) const T_U16: u32 = 2;
pub(crate) const T_I16: u32 = 3;
pub(crate) const T_U32: u32 = 4;
pub(crate) const T_I32: u32 = 5;
pub(crate) const T_F32: u32 = 6;
pub(crate) const T_BOOL: u32 = 7;
pub(crate) const T_STRING: u32 = 8;
pub(crate) const T_ARRAY: u32 = 9;
pub(crate) const T_U64: u32 = 10;
pub(crate) const T_I64: u32 = 11;
pub(crate) const T_F64: u32 = 12;

/// Why a model file was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelRefusal {
    /// The file does not start with the GGUF magic.
    Magic,
    /// A container version this reader does not speak.
    Version,
    /// A count, length or offset points past the bytes that are there.
    Truncated,
    /// More keys, tensors, dimensions, layers or tokens than the declared bounds.
    TooMany,
    /// A key or name longer than its bound.
    NameTooLong,
    /// Not the `llama` architecture.
    Architecture,
    /// Not the `llama` (SentencePiece) tokenizer.
    Tokenizer,
    /// A key the engine needs is absent.
    MissingKey,
    /// A key the engine reads carries a value of the wrong type.
    KeyType,
    /// An array of arrays.
    NestedArray,
    /// A metadata value type the specification does not define.
    ValueType,
    /// A dimension the engine's declared bounds or arithmetic do not cover.
    Dimensions,
    /// The alignment is not a power of two inside the accepted range.
    Alignment,
    /// A tensor stored in an encoding the engine does not read.
    TensorType,
    /// A block-quantised tensor whose elements are not a whole number of blocks.
    TensorBlocks,
    /// A tensor whose shape disagrees with the model's declared dimensions.
    TensorShape,
    /// A tensor that lies outside the data section or off its alignment.
    TensorBounds,
    /// A tensor that starts before the previous one ends.
    TensorOrder,
    /// A tensor the engine does not know.
    UnknownTensor,
    /// The same tensor twice.
    DuplicateTensor,
    /// A tensor the engine needs is absent.
    MissingTensor,
    /// The vocabulary's token, score and type tables disagree, or a special token id is
    /// outside the vocabulary.
    Vocabulary,
    /// A token text longer than the engine decodes.
    TokenTooLong,
    /// A RoPE frequency base the engine has no table for.
    RopeBase,
    /// A weight or a score that is an infinity or a NaN.
    NonFinite,
    /// A weight too large for the fixed-point format.
    WeightOutOfDomain,
    /// A matrix row heavy enough that its dot product could overflow the accumulator.
    AccumulatorOverflow,
    /// The model, or the working memory it needs, does not fit.
    NoMemory,
    /// The volume holding the model could not be read.
    Unreadable,
}

impl ModelRefusal {
    /// The refusal's name, as the boot log and the operator see it.
    pub fn name(self) -> &'static str {
        match self {
            ModelRefusal::Magic => "Magic",
            ModelRefusal::Version => "Version",
            ModelRefusal::Truncated => "Truncated",
            ModelRefusal::TooMany => "TooMany",
            ModelRefusal::NameTooLong => "NameTooLong",
            ModelRefusal::Architecture => "Architecture",
            ModelRefusal::Tokenizer => "Tokenizer",
            ModelRefusal::MissingKey => "MissingKey",
            ModelRefusal::KeyType => "KeyType",
            ModelRefusal::NestedArray => "NestedArray",
            ModelRefusal::ValueType => "ValueType",
            ModelRefusal::Dimensions => "Dimensions",
            ModelRefusal::Alignment => "Alignment",
            ModelRefusal::TensorType => "TensorType",
            ModelRefusal::TensorBlocks => "TensorBlocks",
            ModelRefusal::TensorShape => "TensorShape",
            ModelRefusal::TensorBounds => "TensorBounds",
            ModelRefusal::TensorOrder => "TensorOrder",
            ModelRefusal::UnknownTensor => "UnknownTensor",
            ModelRefusal::DuplicateTensor => "DuplicateTensor",
            ModelRefusal::MissingTensor => "MissingTensor",
            ModelRefusal::Vocabulary => "Vocabulary",
            ModelRefusal::TokenTooLong => "TokenTooLong",
            ModelRefusal::RopeBase => "RopeBase",
            ModelRefusal::NonFinite => "NonFinite",
            ModelRefusal::WeightOutOfDomain => "WeightOutOfDomain",
            ModelRefusal::AccumulatorOverflow => "AccumulatorOverflow",
            ModelRefusal::NoMemory => "NoMemory",
            ModelRefusal::Unreadable => "Unreadable",
        }
    }
}

/// How a tensor's elements are stored: every weight encoding llama.cpp's ggml reads (ADR-279,
/// ADR-280). The discriminant is ggml's type code. The rest of ggml's codes (its integer types,
/// `F64`, and `Q8_1` and `Q8_K`, which ggml only computes with and never reads back as weights)
/// are refused by name, as is every code ggml does not define.
#[allow(non_camel_case_types)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum Encoding {
    /// IEEE-754 singles. Also what every tensor is once the engine has loaded it: a Q20
    /// weight in the same four bytes.
    #[default]
    F32 = 0,
    F16 = 1,
    Q4_0 = 2,
    Q4_1 = 3,
    Q5_0 = 6,
    Q5_1 = 7,
    Q8_0 = 8,
    Q2_K = 10,
    Q3_K = 11,
    Q4_K = 12,
    Q5_K = 13,
    Q6_K = 14,
    IQ2_XXS = 16,
    IQ2_XS = 17,
    IQ3_XXS = 18,
    IQ1_S = 19,
    IQ4_NL = 20,
    IQ3_S = 21,
    IQ2_S = 22,
    IQ4_XS = 23,
    IQ1_M = 29,
    BF16 = 30,
    TQ1_0 = 34,
    TQ2_0 = 35,
    MXFP4 = 39,
    NVFP4 = 40,
    Q1_0 = 41,
    Q2_0 = 42,
    F8_E4M3 = 43,
}

/// Every encoding, with ggml's name for it and the unit it is stored in: how many elements, in
/// how many bytes (`ggml.c`'s `blck_size` and `type_size`).
pub const ENCODINGS: [(Encoding, &str, usize, usize); 29] = [
    (Encoding::F32, "F32", 1, 4),
    (Encoding::F16, "F16", 1, 2),
    (Encoding::Q4_0, "Q4_0", 32, 18),
    (Encoding::Q4_1, "Q4_1", 32, 20),
    (Encoding::Q5_0, "Q5_0", 32, 22),
    (Encoding::Q5_1, "Q5_1", 32, 24),
    (Encoding::Q8_0, "Q8_0", 32, 34),
    (Encoding::Q2_K, "Q2_K", 256, 84),
    (Encoding::Q3_K, "Q3_K", 256, 110),
    (Encoding::Q4_K, "Q4_K", 256, 144),
    (Encoding::Q5_K, "Q5_K", 256, 176),
    (Encoding::Q6_K, "Q6_K", 256, 210),
    (Encoding::IQ2_XXS, "IQ2_XXS", 256, 66),
    (Encoding::IQ2_XS, "IQ2_XS", 256, 74),
    (Encoding::IQ3_XXS, "IQ3_XXS", 256, 98),
    (Encoding::IQ1_S, "IQ1_S", 256, 50),
    (Encoding::IQ4_NL, "IQ4_NL", 32, 18),
    (Encoding::IQ3_S, "IQ3_S", 256, 110),
    (Encoding::IQ2_S, "IQ2_S", 256, 82),
    (Encoding::IQ4_XS, "IQ4_XS", 256, 136),
    (Encoding::IQ1_M, "IQ1_M", 256, 56),
    (Encoding::BF16, "BF16", 1, 2),
    (Encoding::TQ1_0, "TQ1_0", 256, 54),
    (Encoding::TQ2_0, "TQ2_0", 256, 66),
    (Encoding::MXFP4, "MXFP4", 32, 17),
    (Encoding::NVFP4, "NVFP4", 64, 36),
    (Encoding::Q1_0, "Q1_0", 128, 18),
    (Encoding::Q2_0, "Q2_0", 64, 18),
    (Encoding::F8_E4M3, "F8_E4M3", 1, 1),
];

impl Encoding {
    /// The encoding ggml's type `code` names, if it is one the engine reads.
    pub fn of(code: u32) -> Option<Encoding> {
        ENCODINGS.iter().find(|e| e.0 as u32 == code).map(|e| e.0)
    }

    /// The encoding's GGUF tensor type code.
    pub fn code(self) -> u32 {
        self as u32
    }

    fn entry(self) -> &'static (Encoding, &'static str, usize, usize) {
        // Every variant has exactly one entry; the host tests check the table against ggml.
        ENCODINGS
            .iter()
            .find(|e| e.0 == self)
            .unwrap_or(&ENCODINGS[0])
    }

    /// ggml's name for the encoding.
    pub fn name(self) -> &'static str {
        self.entry().1
    }

    /// The unit the encoding is stored in: how many elements, in how many bytes.
    pub fn unit(self) -> (usize, usize) {
        (self.entry().2, self.entry().3)
    }

    /// Whether `elems` elements are a whole number of the encoding's units.
    pub fn whole(self, elems: usize) -> bool {
        elems.is_multiple_of(self.unit().0)
    }

    /// Bytes `elems` elements occupy. Never more than [`ELEM_BYTES`] each.
    pub fn bytes(self, elems: usize) -> usize {
        let (unit_elems, unit_bytes) = self.unit();
        elems / unit_elems * unit_bytes
    }
}

/// Whether the engine decodes `span` at load into room of its own. Singles are converted where
/// they lie; computing on blocks (ADR-281), only vectors are decoded, matrices stay as stored.
pub fn decoded_at_load(span: Span, on_blocks: bool) -> bool {
    span.enc != Encoding::F32 && !(on_blocks && span.rows > 1)
}

/// Where one tensor lies: `rows` rows of `cols` elements, stored as `enc`, starting at byte
/// `off`. A vector is one row.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Span {
    pub off: usize,
    pub rows: usize,
    pub cols: usize,
    pub enc: Encoding,
}

impl Span {
    /// Elements the tensor holds.
    pub fn elems(&self) -> usize {
        self.rows * self.cols
    }

    /// Bytes the tensor occupies.
    pub fn bytes(&self) -> usize {
        self.enc.bytes(self.elems())
    }
}

/// The tensors of one transformer block.
#[derive(Debug, Clone, Copy, Default)]
pub struct LayerSpans {
    pub attn_norm: Span,
    pub attn_q: Span,
    pub attn_k: Span,
    pub attn_v: Span,
    pub attn_output: Span,
    pub ffn_norm: Span,
    pub ffn_gate: Span,
    pub ffn_down: Span,
    pub ffn_up: Span,
}

/// The metadata key by which a model asks to be served over the network (ADR-277): a port, as
/// an unsigned integer. A machine opens no port for a model that does not carry it.
pub const SERVE_PORT_KEY: &[u8] = b"aletheia.serve.port";

/// What a model says about being served over the network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServeKey {
    /// The model does not ask. Nothing is opened.
    Absent,
    /// The model asks to be served on this TCP port.
    Port(u16),
    /// The key is there and is not a port: not an integer, zero, or past 65535. The model is
    /// still a model; the request is refused by name and nothing is opened.
    Malformed,
}

/// Everything the engine needs to know about a model, as offsets into the file's own bytes.
#[derive(Debug)]
pub struct Model {
    pub n_ctx: usize,
    pub n_embd: usize,
    pub n_ff: usize,
    pub n_head: usize,
    pub n_head_kv: usize,
    pub n_layer: usize,
    pub head_dim: usize,
    pub rope_dim: usize,
    /// The normalisation epsilon, as IEEE-754 single bits.
    pub rms_eps_bits: u32,
    pub bos: u32,
    pub eos: u32,
    pub unknown: u32,
    pub add_bos: bool,
    pub add_space_prefix: bool,
    /// Whether the model asks to be served over the network.
    pub serve: ServeKey,
    /// `(offset, length)` of each token's text.
    pub tokens: Vec<(u32, u32)>,
    /// Offset of the per-token F32 scores.
    pub scores_off: usize,
    /// Offset of the per-token I32 types.
    pub types_off: usize,
    pub token_embd: Span,
    pub output_norm: Span,
    /// The output projection. A model without one ties it to the embedding table.
    pub output: Span,
    pub layers: Vec<LayerSpans>,
    /// Every weight tensor, in file order, for the one-time conversion pass.
    pub weights: Vec<Span>,
}

impl Model {
    pub fn vocab(&self) -> usize {
        self.tokens.len()
    }

    /// Bytes of the file the model occupies: where its last tensor ends.
    pub fn extent(&self) -> usize {
        self.weights
            .iter()
            .map(|s| s.off + s.bytes())
            .max()
            .unwrap_or(0)
    }

    /// Bytes the engine needs beyond the file's own to load the model: four for every element
    /// of a tensor that is not stored as singles, because a weight is computed with in four.
    pub fn decoded_bytes(&self) -> usize {
        self.room_bytes(false)
    }

    /// Bytes beyond the file's own the engine needs to load the model, computing on blocks
    /// (ADR-281) or not: four for every element of a tensor [`decoded_at_load`].
    pub fn room_bytes(&self, on_blocks: bool) -> usize {
        self.weights
            .iter()
            .filter(|&&s| decoded_at_load(s, on_blocks))
            .fold(0, |sum, s| sum.saturating_add(s.elems() * ELEM_BYTES))
    }

    /// Point every use of the tensor at `old` to `new`: the engine moves a tensor it decodes.
    /// A tied output projection is the embedding table's span, and moves with it.
    pub fn retarget(&mut self, old: Span, new: Span) {
        let swap = |span: &mut Span| {
            if *span == old {
                *span = new;
            }
        };
        [
            &mut self.token_embd,
            &mut self.output_norm,
            &mut self.output,
        ]
        .into_iter()
        .for_each(swap);
        for l in self.layers.iter_mut() {
            [
                &mut l.attn_norm,
                &mut l.attn_q,
                &mut l.attn_k,
                &mut l.attn_v,
                &mut l.attn_output,
                &mut l.ffn_norm,
                &mut l.ffn_gate,
                &mut l.ffn_down,
                &mut l.ffn_up,
            ]
            .into_iter()
            .for_each(swap);
        }
        self.weights.iter_mut().for_each(swap);
    }
}

struct Cur<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], ModelRefusal> {
        let end = self.p.checked_add(n).ok_or(ModelRefusal::Truncated)?;
        let s = self.b.get(self.p..end).ok_or(ModelRefusal::Truncated)?;
        self.p = end;
        Ok(s)
    }
    fn u32(&mut self) -> Result<u32, ModelRefusal> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn u64(&mut self) -> Result<u64, ModelRefusal> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }
    /// A length the file claims, as a `usize`. One the address space cannot hold is past the
    /// end of any buffer.
    fn len(&mut self) -> Result<usize, ModelRefusal> {
        usize::try_from(self.u64()?).map_err(|_| ModelRefusal::Truncated)
    }
    fn string(&mut self, cap: usize) -> Result<&'a [u8], ModelRefusal> {
        let n = self.len()?;
        if n > self.b.len() - self.p {
            return Err(ModelRefusal::Truncated);
        }
        if n > cap {
            return Err(ModelRefusal::NameTooLong);
        }
        self.take(n)
    }
    /// An unsigned integer value of any integer type. A negative one is the wrong type for
    /// every key the engine reads.
    fn uint(&mut self, ty: u32) -> Result<u64, ModelRefusal> {
        let width = scalar_width(ty).ok_or(ModelRefusal::KeyType)?;
        let s = self.take(width)?;
        let mut raw = [0u8; 8];
        raw[..width].copy_from_slice(s);
        let v = u64::from_le_bytes(raw);
        let negative = match ty {
            T_I8 => v >> 7 == 1,
            T_I16 => v >> 15 == 1,
            T_I32 => v >> 31 == 1,
            T_I64 => v >> 63 == 1,
            T_U8 | T_U16 | T_U32 | T_U64 => false,
            _ => return Err(ModelRefusal::KeyType),
        };
        if negative {
            return Err(ModelRefusal::KeyType);
        }
        Ok(v)
    }
    fn dim(&mut self, ty: u32) -> Result<usize, ModelRefusal> {
        usize::try_from(self.uint(ty)?).map_err(|_| ModelRefusal::Dimensions)
    }
    fn token_id(&mut self, ty: u32) -> Result<u32, ModelRefusal> {
        u32::try_from(self.uint(ty)?).map_err(|_| ModelRefusal::Vocabulary)
    }
    fn boolean(&mut self, ty: u32) -> Result<bool, ModelRefusal> {
        if ty != T_BOOL {
            return Err(ModelRefusal::KeyType);
        }
        Ok(self.take(1)?[0] != 0)
    }
    fn f32_bits(&mut self, ty: u32) -> Result<u32, ModelRefusal> {
        if ty != T_F32 {
            return Err(ModelRefusal::KeyType);
        }
        self.u32()
    }
    fn text(&mut self, ty: u32) -> Result<&'a [u8], ModelRefusal> {
        if ty != T_STRING {
            return Err(ModelRefusal::KeyType);
        }
        self.string(MAX_KEY_LEN)
    }
    /// The header of an array value: its element type and count.
    fn array(&mut self, ty: u32) -> Result<(u32, usize), ModelRefusal> {
        if ty != T_ARRAY {
            return Err(ModelRefusal::KeyType);
        }
        let et = self.u32()?;
        let n = self.len()?;
        Ok((et, n))
    }
    /// Step over a value the engine does not read.
    fn skip(&mut self, ty: u32) -> Result<(), ModelRefusal> {
        match ty {
            T_STRING => {
                let n = self.len()?;
                self.take(n)?;
            }
            T_ARRAY => {
                let et = self.u32()?;
                let n = self.len()?;
                match et {
                    T_ARRAY => return Err(ModelRefusal::NestedArray),
                    T_STRING => {
                        // Each string costs at least its eight-byte length, so a count the
                        // file invented runs out of file, not out of time.
                        for _ in 0..n {
                            let len = self.len()?;
                            self.take(len)?;
                        }
                    }
                    _ => {
                        let width = scalar_width(et).ok_or(ModelRefusal::ValueType)?;
                        self.take(n.checked_mul(width).ok_or(ModelRefusal::Truncated)?)?;
                    }
                }
            }
            _ => {
                self.take(scalar_width(ty).ok_or(ModelRefusal::ValueType)?)?;
            }
        }
        Ok(())
    }
}

fn scalar_width(ty: u32) -> Option<usize> {
    match ty {
        T_U8 | T_I8 | T_BOOL => Some(1),
        T_U16 | T_I16 => Some(2),
        T_U32 | T_I32 | T_F32 => Some(4),
        T_U64 | T_I64 | T_F64 => Some(8),
        _ => None,
    }
}

/// Which tensor a name means.
#[derive(Clone, Copy)]
enum Slot {
    TokenEmbd,
    OutputNorm,
    Output,
    Layer(usize, LayerSlot),
}

#[derive(Clone, Copy)]
enum LayerSlot {
    AttnNorm,
    AttnQ,
    AttnK,
    AttnV,
    AttnOutput,
    FfnNorm,
    FfnGate,
    FfnDown,
    FfnUp,
}

fn slot_of(name: &[u8], n_layer: usize) -> Option<Slot> {
    match name {
        b"token_embd.weight" => return Some(Slot::TokenEmbd),
        b"output_norm.weight" => return Some(Slot::OutputNorm),
        b"output.weight" => return Some(Slot::Output),
        _ => {}
    }
    let rest = name.strip_prefix(b"blk.")?;
    let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    let mut layer = 0usize;
    for &d in &rest[..digits] {
        layer = layer.checked_mul(10)?.checked_add((d - b'0') as usize)?;
    }
    if layer >= n_layer {
        return None;
    }
    let slot = match &rest[digits..] {
        b".attn_norm.weight" => LayerSlot::AttnNorm,
        b".attn_q.weight" => LayerSlot::AttnQ,
        b".attn_k.weight" => LayerSlot::AttnK,
        b".attn_v.weight" => LayerSlot::AttnV,
        b".attn_output.weight" => LayerSlot::AttnOutput,
        b".ffn_norm.weight" => LayerSlot::FfnNorm,
        b".ffn_gate.weight" => LayerSlot::FfnGate,
        b".ffn_down.weight" => LayerSlot::FfnDown,
        b".ffn_up.weight" => LayerSlot::FfnUp,
        _ => return None,
    };
    Some(Slot::Layer(layer, slot))
}

/// A vector with room for exactly `n` elements, or the refusal an allocation failure is.
pub fn try_vec<T>(n: usize) -> Result<Vec<T>, ModelRefusal> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ModelRefusal::NoMemory)?;
    Ok(v)
}

fn place(slot: &mut Span, span: Span) -> Result<(), ModelRefusal> {
    if slot.cols != 0 {
        return Err(ModelRefusal::DuplicateTensor);
    }
    *slot = span;
    Ok(())
}

fn shaped(span: Span, rows: usize, cols: usize) -> Result<(), ModelRefusal> {
    if span.cols == 0 {
        return Err(ModelRefusal::MissingTensor);
    }
    if span.rows != rows || span.cols != cols {
        return Err(ModelRefusal::TensorShape);
    }
    Ok(())
}

/// Read a model's description out of `buf`. Nothing in `buf` is changed and no weight is
/// looked at: the result is offsets, every one of them checked to lie inside `buf`.
pub fn parse(buf: &[u8]) -> Result<Model, ModelRefusal> {
    parse_within(buf, buf.len())
}

/// [`parse`] for a file whose data has not all been read: `buf` is the start of a file of
/// `total` bytes. The header must lie wholly inside `buf`, and is refused as `Truncated`
/// when it does not, which tells the caller to read more; tensors are checked against
/// `total`.
pub fn parse_within(buf: &[u8], total: usize) -> Result<Model, ModelRefusal> {
    if u32::try_from(buf.len()).is_err() {
        // Token offsets are kept in 32 bits.
        return Err(ModelRefusal::NoMemory);
    }
    let mut c = Cur { b: buf, p: 0 };
    if c.take(MAGIC.len()).map_err(|_| ModelRefusal::Magic)? != MAGIC {
        return Err(ModelRefusal::Magic);
    }
    if c.u32()? != VERSION {
        return Err(ModelRefusal::Version);
    }
    let n_tensors = c.u64()?;
    let n_kv = c.u64()?;
    if n_tensors > MAX_TENSORS || n_kv > MAX_KV {
        return Err(ModelRefusal::TooMany);
    }

    let mut arch_seen = false;
    let mut tokenizer_seen = false;
    let mut alignment = DEFAULT_ALIGNMENT;
    let (mut n_ctx, mut n_embd, mut n_ff, mut n_head, mut n_layer) = (0, 0, 0, 0, 0);
    let mut n_head_kv = None;
    let mut rope_dim = None;
    let mut rms_eps_bits = None;
    let (mut bos, mut eos, mut unknown) = (None, None, None);
    let mut add_bos = true;
    let mut add_space_prefix = true;
    let mut serve = ServeKey::Absent;
    let mut tokens: Vec<(u32, u32)> = Vec::new();
    let mut scores = None;
    let mut types = None;

    for _ in 0..n_kv {
        let key = c.string(MAX_KEY_LEN)?;
        let ty = c.u32()?;
        match key {
            b"general.architecture" => {
                if c.text(ty)? != b"llama" {
                    return Err(ModelRefusal::Architecture);
                }
                arch_seen = true;
            }
            b"general.alignment" => {
                alignment = c.dim(ty).map_err(|_| ModelRefusal::Alignment)?;
            }
            b"tokenizer.ggml.model" => {
                if c.text(ty)? != b"llama" {
                    return Err(ModelRefusal::Tokenizer);
                }
                tokenizer_seen = true;
            }
            b"llama.context_length" => n_ctx = c.dim(ty)?,
            b"llama.embedding_length" => n_embd = c.dim(ty)?,
            b"llama.feed_forward_length" => n_ff = c.dim(ty)?,
            b"llama.attention.head_count" => n_head = c.dim(ty)?,
            b"llama.attention.head_count_kv" => n_head_kv = Some(c.dim(ty)?),
            b"llama.block_count" => n_layer = c.dim(ty)?,
            b"llama.rope.dimension_count" => rope_dim = Some(c.dim(ty)?),
            b"llama.rope.freq_base" => {
                if c.f32_bits(ty)? != ROPE_FREQ_BASE_BITS {
                    return Err(ModelRefusal::RopeBase);
                }
            }
            b"llama.attention.layer_norm_rms_epsilon" => rms_eps_bits = Some(c.f32_bits(ty)?),
            b"tokenizer.ggml.bos_token_id" => bos = Some(c.token_id(ty)?),
            b"tokenizer.ggml.eos_token_id" => eos = Some(c.token_id(ty)?),
            b"tokenizer.ggml.unknown_token_id" => unknown = Some(c.token_id(ty)?),
            b"tokenizer.ggml.add_bos_token" => add_bos = c.boolean(ty)?,
            b"tokenizer.ggml.add_space_prefix" => add_space_prefix = c.boolean(ty)?,
            key if key == SERVE_PORT_KEY => {
                serve = match scalar_width(ty) {
                    Some(_) if ty != T_BOOL && ty != T_F32 && ty != T_F64 => match c.uint(ty) {
                        Ok(port) => u16::try_from(port)
                            .ok()
                            .filter(|&p| p != 0)
                            .map_or(ServeKey::Malformed, ServeKey::Port),
                        // A negative number is not a port either.
                        Err(ModelRefusal::KeyType) => ServeKey::Malformed,
                        Err(cut_short) => return Err(cut_short),
                    },
                    _ => {
                        c.skip(ty)?;
                        ServeKey::Malformed
                    }
                };
            }
            b"tokenizer.ggml.tokens" => {
                let (et, n) = c.array(ty)?;
                if et != T_STRING {
                    return Err(ModelRefusal::KeyType);
                }
                // A string costs at least eight bytes, so a count the file could not hold is
                // refused before anything is reserved for it.
                if n > MAX_VOCAB {
                    return Err(ModelRefusal::TooMany);
                }
                if n > (buf.len() - c.p) / 8 {
                    return Err(ModelRefusal::Truncated);
                }
                tokens = try_vec(n)?;
                for _ in 0..n {
                    let len = c.len()?;
                    if len > buf.len() - c.p {
                        return Err(ModelRefusal::Truncated);
                    }
                    if len > MAX_TOKEN_LEN {
                        return Err(ModelRefusal::TokenTooLong);
                    }
                    tokens.push((c.p as u32, len as u32));
                    c.take(len)?;
                }
            }
            b"tokenizer.ggml.scores" => {
                let (et, n) = c.array(ty)?;
                if et != T_F32 {
                    return Err(ModelRefusal::KeyType);
                }
                scores = Some((c.p, n));
                c.take(n.checked_mul(ELEM_BYTES).ok_or(ModelRefusal::Truncated)?)?;
            }
            b"tokenizer.ggml.token_type" => {
                let (et, n) = c.array(ty)?;
                if et != T_I32 {
                    return Err(ModelRefusal::KeyType);
                }
                types = Some((c.p, n));
                c.take(n.checked_mul(ELEM_BYTES).ok_or(ModelRefusal::Truncated)?)?;
            }
            _ => c.skip(ty)?,
        }
    }

    if !arch_seen || !tokenizer_seen {
        return Err(ModelRefusal::MissingKey);
    }
    let rms_eps_bits = rms_eps_bits.ok_or(ModelRefusal::MissingKey)?;
    let (scores_off, n_scores) = scores.ok_or(ModelRefusal::MissingKey)?;
    let (types_off, n_types) = types.ok_or(ModelRefusal::MissingKey)?;
    let vocab = tokens.len();
    if vocab == 0 || n_scores != vocab || n_types != vocab {
        return Err(ModelRefusal::Vocabulary);
    }
    let in_vocab = |id: Option<u32>| match id {
        Some(id) if (id as usize) < vocab => Ok(id),
        _ => Err(ModelRefusal::Vocabulary),
    };
    let bos = in_vocab(bos)?;
    let eos = in_vocab(eos)?;
    let unknown = in_vocab(unknown.or(Some(0)))?;

    if !alignment.is_power_of_two() || !(ELEM_BYTES..=MAX_ALIGNMENT).contains(&alignment) {
        return Err(ModelRefusal::Alignment);
    }
    let n_head_kv = n_head_kv.unwrap_or(n_head);
    if n_ctx == 0
        || n_embd == 0
        || n_embd > MAX_EMBD
        || n_ff == 0
        || n_ff > MAX_FF
        || n_layer == 0
        || n_layer > MAX_LAYERS
        || n_head == 0
        || !n_embd.is_multiple_of(n_head)
        || n_head_kv == 0
        || !n_head.is_multiple_of(n_head_kv)
    {
        return Err(ModelRefusal::Dimensions);
    }
    let head_dim = n_embd / n_head;
    let rope_dim = rope_dim.unwrap_or(head_dim);
    if head_dim > MAX_HEAD_DIM || rope_dim > head_dim || !rope_dim.is_multiple_of(2) {
        return Err(ModelRefusal::Dimensions);
    }

    let mut token_embd = Span::default();
    let mut output_norm = Span::default();
    let mut output = Span::default();
    let mut layers: Vec<LayerSpans> = try_vec(n_layer)?;
    layers.resize(n_layer, LayerSpans::default());
    let mut weights: Vec<Span> = try_vec(n_tensors as usize)?;
    // Offsets in the directory are relative to a data section whose start is only known
    // once the directory has been read, so they are checked in a second pass.
    for _ in 0..n_tensors {
        let name = c.string(MAX_TENSOR_NAME)?;
        let n_dims = c.u32()?;
        if n_dims == 0 || n_dims > MAX_DIMS {
            return Err(ModelRefusal::TooMany);
        }
        let mut dims = [1usize; MAX_DIMS as usize];
        for d in dims.iter_mut().take(n_dims as usize) {
            *d = c.len()?;
        }
        let enc = Encoding::of(c.u32()?).ok_or(ModelRefusal::TensorType)?;
        let off = c.len()?;
        // The engine's tensors are vectors and matrices; GGUF lists the row length first.
        if dims[2] != 1 || dims[3] != 1 || dims[0] == 0 || dims[1] == 0 {
            return Err(ModelRefusal::TensorShape);
        }
        let span = Span {
            off,
            rows: dims[1],
            cols: dims[0],
            enc,
        };
        let elems = dims[0]
            .checked_mul(dims[1])
            .filter(|n| n.checked_mul(ELEM_BYTES).is_some())
            .ok_or(ModelRefusal::TensorBounds)?;
        // ggml's reader asks it of every row (gguf.cpp); this asks it of the whole tensor, a
        // superset: the decoder walks elements, so a block spanning two rows decodes the same.
        if !enc.whole(elems) {
            return Err(ModelRefusal::TensorBlocks);
        }
        match slot_of(name, n_layer).ok_or(ModelRefusal::UnknownTensor)? {
            Slot::TokenEmbd => place(&mut token_embd, span)?,
            Slot::OutputNorm => place(&mut output_norm, span)?,
            Slot::Output => place(&mut output, span)?,
            Slot::Layer(l, slot) => {
                let layer = &mut layers[l];
                let target = match slot {
                    LayerSlot::AttnNorm => &mut layer.attn_norm,
                    LayerSlot::AttnQ => &mut layer.attn_q,
                    LayerSlot::AttnK => &mut layer.attn_k,
                    LayerSlot::AttnV => &mut layer.attn_v,
                    LayerSlot::AttnOutput => &mut layer.attn_output,
                    LayerSlot::FfnNorm => &mut layer.ffn_norm,
                    LayerSlot::FfnGate => &mut layer.ffn_gate,
                    LayerSlot::FfnDown => &mut layer.ffn_down,
                    LayerSlot::FfnUp => &mut layer.ffn_up,
                };
                place(target, span)?;
            }
        }
        weights.push(span);
    }

    let data_start =
        c.p.checked_next_multiple_of(alignment)
            .ok_or(ModelRefusal::Truncated)?;
    let mut floor = data_start;
    let resolve = |span: &mut Span| -> Result<(), ModelRefusal> {
        if span.cols == 0 {
            return Ok(());
        }
        if !span.off.is_multiple_of(alignment) {
            return Err(ModelRefusal::TensorBounds);
        }
        let start = data_start
            .checked_add(span.off)
            .ok_or(ModelRefusal::TensorBounds)?;
        let end = start
            .checked_add(span.bytes())
            .ok_or(ModelRefusal::TensorBounds)?;
        if end > total {
            return Err(ModelRefusal::TensorBounds);
        }
        span.off = start;
        Ok(())
    };
    resolve(&mut token_embd)?;
    resolve(&mut output_norm)?;
    resolve(&mut output)?;
    for layer in layers.iter_mut() {
        resolve(&mut layer.attn_norm)?;
        resolve(&mut layer.attn_q)?;
        resolve(&mut layer.attn_k)?;
        resolve(&mut layer.attn_v)?;
        resolve(&mut layer.attn_output)?;
        resolve(&mut layer.ffn_norm)?;
        resolve(&mut layer.ffn_gate)?;
        resolve(&mut layer.ffn_down)?;
        resolve(&mut layer.ffn_up)?;
    }
    // The conversion pass rewrites each tensor in place, so two that overlap would be
    // converted twice. Every writer lays tensors out in directory order; a file that does
    // not is refused.
    for span in weights.iter_mut() {
        resolve(span)?;
        if span.off < floor {
            return Err(ModelRefusal::TensorOrder);
        }
        floor = span.off + span.bytes();
    }

    let kv_dim = n_head_kv * head_dim;
    shaped(token_embd, vocab, n_embd)?;
    shaped(output_norm, 1, n_embd)?;
    if output.cols == 0 {
        output = token_embd;
    }
    shaped(output, vocab, n_embd)?;
    for layer in &layers {
        shaped(layer.attn_norm, 1, n_embd)?;
        shaped(layer.attn_q, n_embd, n_embd)?;
        shaped(layer.attn_k, kv_dim, n_embd)?;
        shaped(layer.attn_v, kv_dim, n_embd)?;
        shaped(layer.attn_output, n_embd, n_embd)?;
        shaped(layer.ffn_norm, 1, n_embd)?;
        shaped(layer.ffn_gate, n_ff, n_embd)?;
        shaped(layer.ffn_up, n_ff, n_embd)?;
        shaped(layer.ffn_down, n_embd, n_ff)?;
    }

    Ok(Model {
        n_ctx,
        n_embd,
        n_ff,
        n_head,
        n_head_kv,
        n_layer,
        head_dim,
        rope_dim,
        rms_eps_bits,
        bos,
        eos,
        unknown,
        add_bos,
        add_space_prefix,
        serve,
        tokens,
        scores_off,
        types_off,
        token_embd,
        output_norm,
        output,
        layers,
        weights,
    })
}
