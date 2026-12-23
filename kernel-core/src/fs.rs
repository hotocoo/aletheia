//! A named-object filesystem namespace over the journaled block store (REQ-FS-001, ADR-035).
//!
//! [`crate::storage`] gives an all-or-nothing multi-block write; [`crate::device`] gives capability
//! gating over a device. What was missing between them and anything user-visible is a **namespace**:
//! stable names for durable objects, and a mutation model where *creating or deleting a name is as
//! crash-atomic as writing one block*. That is this module.
//!
//! ## Layout (all durable state lives on the device)
//!
//! ```text
//! block 0                       journal commit record  (crate::storage)
//! blocks 1..=MAX_ENTRIES        journal slots           (crate::storage)
//! DATA_START                    directory block         (this module)
//! DATA_START + 1                allocation bitmap       (this module)
//! DATA_START + 2 ..             file data blocks        (this module)
//! ```
//!
//! A directory block is 64 fixed 64-byte slots. In the first one slot 0 is the header (magic,
//! version, and where the other directory blocks are), slots
//! `1..` are entries (`name` NUL-padded, first data block, byte length, and flags with the checksum). The bitmap is one
//! block, one bit per data block. Both are ordinary home blocks — so a `Filesystem` holds **no**
//! durable state of its own beyond the journal's sequence, and any mount can read any device.
//!
//! ## Every mutation is one transaction
//!
//! [`Filesystem::create`] and [`Filesystem::remove`] each build a *single* journal transaction
//! containing every block they change — the file's data blocks, the bitmap, and the directory — and
//! commit it. Therefore a crash at any point leaves either the whole name (with its bytes, and its
//! blocks marked allocated) or none of it: there is no state where a directory entry points at blocks
//! the bitmap calls free, or where a name exists with unwritten contents. Because the journal bounds a
//! transaction at [`crate::storage::MAX_ENTRIES`] blocks and two of those slots are always the
//! directory and the bitmap, a file is bounded at [`MAX_FILE_BLOCKS`] blocks — the bound is *refused*,
//! never silently truncated.
//!
//! [`Filesystem::remove`] also **erases**: the file's data blocks are written back as zeros inside the
//! same transaction, the storage-layer twin of erase-on-free (ADR-033). A block returned to the free
//! map carries no bytes of the object that used to live there.
//!
//! ## Two copies of what must not be lost (REQ-FS-008, ADR-312)
//!
//! `.users` and `.owners` each have a second copy under a name no caller can give, written in the
//! same transaction, and the header has one at the end of the bitmap block. [`Filesystem::mount`]
//! restores from the good one. A record with no good copy is refused as damaged, never absent.
//!
//! ## The directory grows (REQ-FS-009, ADR-329)
//!
//! When the first block is full, up to three more are taken from the end of the data area, each by
//! a transaction of its own, and named by the header and its copy. Slot numbers run through them:
//! block `k` holds slots `64 k + 1 ..= 64 k + 63`. A grown image is version 2.
//!
//! ## Not claimed (explicit scope, ADR-035)
//!
//! One flat namespace (no directories), one bitmap block (so at most [`MAX_DATA_BLOCKS`] data blocks),
//! contiguous extents only (a create can fail with [`FsError::NoSpace`] on fragmentation even when the
//! total free count would fit), no repair of a damaged object ([`Filesystem::repair`] rebuilds the
//! block map only, ADR-294, and [`Filesystem::drop_damaged`] removes one damaged entry, ADR-304), and no
//! capability gating *inside* this module — authority is applied by wrapping the device in
//! [`crate::device::DeviceGuard`], so the namespace is a mechanism and the policy stays in the
//! capability engine.
//!
//! ## Damage is refused by name (REQ-FS-004, ADR-288)
//!
//! Each entry keeps a checksum over its name field and its bytes, in the upper bits of the flags
//! word. Every read verifies the whole object and answers [`FsError::Damaged`] on a mismatch, and
//! [`Filesystem::fsck`] checks the whole namespace. An entry written before this has none: it is
//! unchecked, reads as before, and gains one when next written. The checksum detects accident, not
//! an attacker, who can recompute it.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::storage::{
    fnv1a, BlockDevice, Journal, StorageError, BLOCK_SIZE, DATA_START, FNV_BASIS, MAX_ENTRIES,
};

/// Directory-block magic ("AlFs\0\0\0\1").
const FS_MAGIC: u64 = 0x416C_4673_0000_0001;
/// On-disk format version. A mount refuses anything else rather than guessing.
const FS_VERSION: u64 = 1;

/// Bytes per directory slot. Slot 0 is the header; the rest are entries.
const SLOT: usize = 64;
/// Longest name in bytes (the entry's name field, NUL-padded).
pub const MAX_NAME: usize = 40;
/// Entry field offsets within a slot.
const E_NAME: usize = 0;
const E_START: usize = 40;
const E_LEN: usize = 48;
const E_FLAGS: usize = 56;
/// Entry flag: this slot names a live object.
const F_USED: u64 = 1;
/// Entry flag: the bits from [`SUM_SHIFT`] up hold the object's checksum. A live entry without it
/// has flags of exactly [`F_USED`], as written before checksums; anything else is damage.
const F_SUM: u64 = 2;
/// Where the checksum sits in the flags word: above the two flags. The low 62 bits of FNV-1a are
/// kept, so a change to any single byte still changes the sum.
const SUM_SHIFT: u32 = 2;

/// The directory block, then the bitmap block, then file data.
pub const DIR_BLOCK: usize = DATA_START;
pub const BITMAP_BLOCK: usize = DATA_START + 1;
pub const FILE_DATA_START: usize = DATA_START + 2;

/// Slots in one directory block; the first of each is not an entry.
const SLOTS: usize = BLOCK_SIZE / SLOT;
/// Directory blocks at most: [`DIR_BLOCK`] and the ones taken from the data area as it fills.
pub const MAX_DIR_BLOCKS: usize = 4;
/// Number of nameable objects. A machine record and its copy take two.
pub const MAX_FILES: usize = MAX_DIR_BLOCKS * (SLOTS - 1);
/// The highest slot number.
pub const LAST_SLOT: usize = MAX_DIR_BLOCKS * SLOTS - 1;

/// Whether `slot` is a slot number that can hold an entry.
pub fn is_slot(slot: usize) -> bool {
    slot <= LAST_SLOT && !slot.is_multiple_of(SLOTS)
}

/// The directory blocks of a namespace, in slot order; 0 marks one not taken.
type Dirs = [usize; MAX_DIR_BLOCKS];
/// Directory block 0 alone: an image that never grew.
const ONE_DIR: Dirs = [DIR_BLOCK, 0, 0, 0];
/// Version of an image whose directory has more than one block (ADR-329).
const FS_VERSION_GROWN: u64 = 2;
/// Opens each further directory block, followed by its index, so a wrong pointer never has an
/// object's bytes read as entries.
const DIR_MAGIC: u64 = 0x416C_4469_7200_0001;
/// Name `fsck` gives a further directory block the block map calls free.
const DIR_NAME: &str = ".directory";
/// Where the header keeps the further blocks' indices; their checksum follows them.
const H_DIRS: usize = 16;
const DIRS_BYTES: usize = (MAX_DIR_BLOCKS - 1) * 8;

fn dir_count(dirs: &Dirs) -> usize {
    dirs.iter().filter(|&&d| d != 0).count()
}

/// The layout one header copy records, `None` when it is not a good one: the magic at `magic`, the
/// version after it, and for a grown image the block indices at `at` with their checksum.
fn layout(buf: &[u8; BLOCK_SIZE], magic: usize, at: usize, cap: usize) -> Option<Dirs> {
    if le64(buf, magic) != FS_MAGIC {
        return None;
    }
    let version = le64(buf, magic + 8);
    if version == FS_VERSION {
        return Some(ONE_DIR);
    }
    if version != FS_VERSION_GROWN
        || le64(buf, at + DIRS_BYTES) != fnv1a(FNV_BASIS, &buf[at..at + DIRS_BYTES])
    {
        return None;
    }
    let mut dirs = ONE_DIR;
    for k in 1..MAX_DIR_BLOCKS {
        let d = le64(buf, at + (k - 1) * 8) as usize;
        if d == 0 {
            break;
        }
        if d < FILE_DATA_START || d - FILE_DATA_START >= cap || dirs[..k].contains(&d) {
            return None;
        }
        dirs[k] = d;
    }
    (dirs[1] != 0).then_some(dirs)
}

fn put_layout(buf: &mut [u8; BLOCK_SIZE], magic: usize, at: usize, dirs: &Dirs) {
    let grown = dirs[1] != 0;
    put64(buf, magic, FS_MAGIC);
    let version = if grown { FS_VERSION_GROWN } else { FS_VERSION };
    put64(buf, magic + 8, version);
    for (k, &d) in dirs.iter().skip(1).enumerate() {
        put64(buf, at + k * 8, d as u64);
    }
    let sum = if grown {
        fnv1a(FNV_BASIS, &buf[at..at + DIRS_BYTES])
    } else {
        0
    };
    put64(buf, at + DIRS_BYTES, sum);
}

fn is_dir_block(buf: &[u8; BLOCK_SIZE], k: usize) -> bool {
    k == 0 || (le64(buf, 0) == DIR_MAGIC && le64(buf, 8) == k as u64)
}

/// An entry found, with the directory block that holds it.
struct Hit {
    slot: usize,
    /// The device block.
    at: usize,
    /// The slot within that block.
    i: usize,
    buf: [u8; BLOCK_SIZE],
}
/// Data blocks a single transaction can carry: the journal's bound minus the directory and bitmap.
pub const MAX_FILE_BLOCKS: usize = MAX_ENTRIES - 2;
/// Largest object this namespace accepts (refused above, never truncated).
pub const MAX_FILE_BYTES: usize = MAX_FILE_BLOCKS * BLOCK_SIZE;
/// The machine's records and the name of each one's second copy (ADR-312). `/` is refused in every
/// name a caller gives, on this kernel and every older one, so no command and no program can
/// create, write, read or remove a copy.
const RECORDS: [(&str, &str); 2] = [
    (crate::login::RECORD, "/users"),
    (crate::login::OWNERS, "/owners"),
];
/// Bytes at the end of the bitmap block that are not map bits: the header's second copy and which
/// records were ever written, kept in another block than the directory (ADR-312).
const TAIL: usize = 64;
const T_MAGIC: usize = BLOCK_SIZE - TAIL;
const T_RECORDS: usize = T_MAGIC + 16;
const T_DIRS: usize = T_MAGIC + 24;

/// Whether `name` is the second copy of a machine record.
pub fn is_copy(name: &str) -> bool {
    RECORDS.iter().any(|&(_, c)| c == name)
}

fn record_index(name: &str) -> Option<usize> {
    RECORDS.iter().position(|&(n, _)| n == name)
}

/// Whether the bitmap block's tail may be written. No kernel ever put a map bit there on a device
/// of at most [`MAX_DATA_BLOCKS`]; on a larger one it must be unused or already this format's.
fn tail_is_ours<D: BlockDevice>(dev: &D, bitmap: &[u8; BLOCK_SIZE]) -> bool {
    dev.num_blocks() <= FILE_DATA_START + MAX_DATA_BLOCKS
        || le64(bitmap, T_MAGIC) == FS_MAGIC
        || bitmap[T_MAGIC..].iter().all(|&b| b == 0)
}

fn put_tail(bitmap: &mut [u8; BLOCK_SIZE], dirs: &Dirs) {
    put_layout(bitmap, T_MAGIC, T_DIRS, dirs);
}

/// Blocks `repair` erases in one transaction: the journal's bound minus the block map (ADR-308).
pub const ERASE_PER_COMMIT: usize = MAX_ENTRIES - 1;
/// Data blocks one bitmap block can track.
pub const MAX_DATA_BLOCKS: usize = (BLOCK_SIZE - TAIL) * 8;

/// Why a namespace operation failed. Every failure is a refusal with a reason — never a partial write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsError {
    /// The device is too small to hold a directory, a bitmap and any data.
    DeviceTooSmall,
    /// The directory block carries no/unknown magic or version — refuse rather than guess.
    NotFormatted,
    /// The name is empty, too long, or contains a reserved byte (NUL or `/`).
    BadName,
    /// A live object already owns this name.
    Exists,
    /// No object owns this name.
    NotFound,
    /// No free directory slot, or no contiguous free extent large enough.
    NoSpace,
    /// The object exceeds [`MAX_FILE_BYTES`] — one mutation must fit in one transaction.
    TooLarge,
    /// The directory or bitmap describes something impossible (e.g. an extent off the device).
    Corrupt,
    /// The underlying journal/device reported a failure. Surfaced, never swallowed.
    Storage(StorageError),
    /// The named object's bytes or name do not match the checksum in its entry.
    Damaged(ObjectName),
}

/// A name carried inside an error, inline so that [`FsError`] stays `Copy` and allocates nothing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ObjectName([u8; MAX_NAME]);

impl ObjectName {
    /// The name as text; what is not UTF-8 is shown as `?`.
    pub fn as_str(&self) -> &str {
        let end = self.0.iter().position(|&b| b == 0).unwrap_or(MAX_NAME);
        core::str::from_utf8(&self.0[..end]).unwrap_or("?")
    }
}

impl From<&str> for ObjectName {
    /// `name` must be a valid name (at most [`MAX_NAME`] bytes).
    fn from(name: &str) -> Self {
        let mut n = [0u8; MAX_NAME];
        n[..name.len()].copy_from_slice(name.as_bytes());
        ObjectName(n)
    }
}

impl core::fmt::Debug for ObjectName {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self.as_str(), f)
    }
}

/// The checksum of a live slot, started over its name field; feed it the object's bytes and pass
/// the result to [`sum_matches`].
fn sum_start(dir: &[u8; BLOCK_SIZE], slot: usize) -> u64 {
    let off = slot * SLOT + E_NAME;
    fnv1a(FNV_BASIS, &dir[off..off + MAX_NAME])
}

/// Whether `slot` records a checksum (`Some(true)` when `sum` is it), or records none (`None`).
/// Flags that no writer produces count as a mismatch.
fn sum_matches(dir: &[u8; BLOCK_SIZE], slot: usize, sum: u64) -> Option<bool> {
    match le64(dir, slot * SLOT + E_FLAGS) {
        F_USED => None,
        f => Some(f == F_USED | F_SUM | (sum << SUM_SHIFT)),
    }
}

/// Fill `slot` with a live entry. The one place an entry is written, so none lacks its checksum.
fn put_entry(dir: &mut [u8; BLOCK_SIZE], slot: usize, name: &str, start: usize, data: &[u8]) {
    let off = slot * SLOT;
    dir[off..off + SLOT].fill(0);
    dir[off + E_NAME..off + E_NAME + name.len()].copy_from_slice(name.as_bytes());
    put64(dir, off + E_START, start as u64);
    put64(dir, off + E_LEN, data.len() as u64);
    let sum = fnv1a(sum_start(dir, slot), data);
    put64(dir, off + E_FLAGS, F_USED | F_SUM | (sum << SUM_SHIFT));
}

/// Whether an extent lies inside the data area the bitmap tracks, without overflowing on an entry
/// that holds nonsense.
fn extent_ok<D: BlockDevice>(dev: &D, start: usize, len: usize) -> bool {
    start.checked_sub(FILE_DATA_START).is_some_and(|first| {
        first
            .checked_add(len.div_ceil(BLOCK_SIZE))
            .is_some_and(|end| end <= Filesystem::data_capacity(dev))
    })
}

/// One thing [`Filesystem::fsck`] found wrong. Names objects, never their contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// The directory header is not this format's.
    Header,
    /// A live slot whose name field no writer produces.
    Name { slot: usize },
    /// A further directory block does not say it is one, so its entries are not read.
    Directory { block: usize },
    /// Two live slots hold one name.
    Duplicate(ObjectName),
    /// An entry's extent does not lie in the data area.
    Extent(ObjectName),
    /// Two objects claim a block.
    Overlap(ObjectName, ObjectName),
    /// An object's blocks are marked free.
    Unallocated(ObjectName),
    /// A slot not marked live still holds bytes: a removed one is all zeros, so this may be an
    /// entry that lost its "used" flag (ADR-294).
    Residue { slot: usize },
    /// Data blocks `first..=last` (device indexes) are marked used and no object owns them.
    Leaked { first: usize, last: usize },
    /// The object's bytes or name do not match its checksum.
    Damaged(ObjectName),
    /// The device would not return the object's blocks.
    Unreadable(ObjectName),
}

impl core::fmt::Display for Problem {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Problem::Header => write!(f, "the directory header is damaged"),
            Problem::Directory { block } => write!(f, "directory block {block} is damaged"),
            Problem::Name { slot } => write!(f, "slot {slot}: bad name"),
            Problem::Duplicate(n) => write!(f, "{}: the name is used twice", n.as_str()),
            Problem::Extent(n) => write!(f, "{}: extent outside the data area", n.as_str()),
            Problem::Overlap(a, b) => {
                write!(f, "{}: shares blocks with {}", b.as_str(), a.as_str())
            }
            Problem::Unallocated(n) => write!(f, "{}: its blocks are marked free", n.as_str()),
            Problem::Residue { slot } => write!(f, "slot {slot}: not live but not empty"),
            Problem::Leaked { first, last } => {
                write!(
                    f,
                    "blocks {first}..={last}: marked used, owned by no object"
                )
            }
            Problem::Damaged(n) => write!(f, "{}: damaged (checksum mismatch)", n.as_str()),
            Problem::Unreadable(n) => write!(f, "{}: the device cannot read it", n.as_str()),
        }
    }
}

/// What an [`Filesystem::fsck`] pass counted.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FsckSummary {
    pub objects: usize,
    /// Objects written before checksums: readable, not verifiable. Not a problem.
    pub unchecked: usize,
    pub problems: usize,
    /// Bit `n`: directory slot `n` is judged damaged, so [`Filesystem::drop_damaged`] takes it
    /// (ADR-304). Slot 0 is the header and is never set.
    pub damaged: SlotSet,
}

/// How far an entry's own checksum vouches for it, to tell which of two conflicting entries is
/// at fault (ADR-304).
const TRUST_NONE: u8 = 0;
const TRUST_UNCHECKED: u8 = 1;
const TRUST_VERIFIED: u8 = 2;

/// A [`SlotSet`] keeps a `u64` per directory block, a bit per slot.
const _: () = assert!(SLOTS <= 64);
/// A set of slot numbers, a bit each.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotSet(pub [u64; MAX_DIR_BLOCKS]);

impl SlotSet {
    pub fn has(&self, slot: usize) -> bool {
        slot <= LAST_SLOT && self.0[slot / SLOTS] & (1 << (slot % SLOTS)) != 0
    }
    fn insert(&mut self, slot: usize) {
        self.0[slot / SLOTS] |= 1 << (slot % SLOTS);
    }
}

/// What [`Filesystem::drop_damaged`] did (ADR-304).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// Nothing was written: `fsck` does not judge that slot damaged.
    Refused,
    /// The slot is now all zeros. `name`, `start` and `len` are what it held, unverified; `live`
    /// is false for a slot that was not marked used.
    Done {
        name: ObjectName,
        start: u64,
        len: u64,
        live: bool,
    },
}

/// What [`Filesystem::repair`] did (ADR-294).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Repair {
    /// Nothing was written: `blockers` problems leave it unknown which blocks are owned.
    Refused { blockers: usize },
    /// The block map now says what the live entries claim: `freed` leaked blocks returned,
    /// `claimed` owned blocks marked used. Both zero means nothing was written.
    Done { freed: usize, claimed: usize },
}

impl From<StorageError> for FsError {
    fn from(e: StorageError) -> Self {
        FsError::Storage(e)
    }
}

fn le64(buf: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(a)
}

fn put64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

/// A name is 1..=[`MAX_NAME`] bytes and may not contain NUL (the padding sentinel) or `/` (reserved
/// for a future hierarchy, refused now so today's names stay valid when one exists).
fn valid_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= MAX_NAME && !b.contains(&0) && !b.contains(&b'/')
}

/// One live directory entry, decoded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    /// First data block (absolute device block index).
    pub start: usize,
    /// Object length in bytes.
    pub len: usize,
}

impl DirEntry {
    /// Blocks the object occupies (a zero-length object occupies none).
    pub fn blocks(&self) -> usize {
        self.len.div_ceil(BLOCK_SIZE)
    }
}

/// The namespace. Holds only the journal (whose durable state is on the device), so a fresh `mount`
/// of the same device sees exactly what the last committed transaction left.
pub struct Filesystem {
    journal: Journal,
    /// The transaction staging buffer, GROWN ONCE and reused by every commit (ADR-088). Each
    /// entry is a whole block, so building a fresh `Vec` per write cost about sixteen kilobytes
    /// of a heap that never frees (ADR-063) — a few hundred writes and an interactive session had
    /// eaten the machine. It starts EMPTY rather than reserving the journal's 64-entry ceiling:
    /// that reservation would be 262 KiB per mount, and a boot that mounts a dozen namespaces
    /// would pay for transactions it never runs. It settles at the largest transaction this
    /// filesystem actually commits, and never grows again.
    staging: Vec<(usize, [u8; BLOCK_SIZE])>,
}

impl Filesystem {
    /// How many data blocks this device can track (bounded by the bitmap and by the device itself).
    fn data_capacity<D: BlockDevice>(dev: &D) -> usize {
        let n = dev.num_blocks();
        if n <= FILE_DATA_START {
            return 0;
        }
        core::cmp::min(n - FILE_DATA_START, MAX_DATA_BLOCKS)
    }

    /// Write an empty namespace: a directory with only its header and an all-free bitmap, committed as
    /// one transaction so a crash mid-format leaves an unformatted device rather than half a namespace.
    pub fn format<D: BlockDevice>(dev: &mut D) -> Result<(), FsError> {
        if Self::data_capacity(dev) == 0 {
            return Err(FsError::DeviceTooSmall);
        }
        let mut dir = [0u8; BLOCK_SIZE];
        put_layout(&mut dir, 0, H_DIRS, &ONE_DIR);
        let mut bitmap = [0u8; BLOCK_SIZE];
        put_tail(&mut bitmap, &ONE_DIR);
        let mut journal = Journal::new();
        journal.commit(dev, &[(DIR_BLOCK, dir), (BITMAP_BLOCK, bitmap)])?;
        Ok(())
    }

    /// Recover the device (replaying a committed transaction if one is pending), then verify the
    /// directory header. A header or a machine record with one good copy is restored from it
    /// (ADR-312). Refuses a device that carries no namespace (`NotFormatted`, which a caller may
    /// format) and, apart from it, one whose header is lost or unknown (`Corrupt`, which no caller
    /// may format).
    pub fn mount<D: BlockDevice>(dev: &mut D) -> Result<Self, FsError> {
        if Self::data_capacity(dev) == 0 {
            return Err(FsError::DeviceTooSmall);
        }
        let mut journal = Journal::new();
        journal.recover(dev)?;
        let mut fs = Filesystem {
            journal,
            staging: Vec::new(),
        };
        fs.heal_header(dev)?;
        for i in 0..RECORDS.len() {
            match fs.heal_record(dev, i) {
                // A commit that failed part-way leaves home blocks for the next mount to replay.
                Err(FsError::Storage(e)) if e != StorageError::Unauthorized => return Err(e.into()),
                // No room or no authority to write: the record stays as it is, and reads judge it.
                _ => {}
            }
        }
        Ok(fs)
    }

    fn heal_header<D: BlockDevice>(&mut self, dev: &mut D) -> Result<(), FsError> {
        let mut dir = self.journal.read(dev, DIR_BLOCK)?;
        let mut bitmap = self.bitmap(dev)?;
        let cap = Self::data_capacity(dev);
        let first = layout(&dir, 0, H_DIRS, cap);
        let second = layout(&bitmap, T_MAGIC, T_DIRS, cap);
        // The directory never shrinks: of two good copies the one naming more blocks is newer.
        let chosen = match (first, second) {
            (Some(a), Some(b)) if dir_count(&b) > dir_count(&a) => Some(b),
            _ => first.or(second),
        };
        let Some(dirs) = chosen else {
            return Err(
                if le64(&dir, 0) == FS_MAGIC
                    || le64(&bitmap, T_MAGIC) == FS_MAGIC
                    || Self::holds_an_entry(dev, &dir)
                {
                    FsError::Corrupt
                } else {
                    FsError::NotFormatted
                },
            );
        };
        self.journal.fence = dirs[1] != 0;
        if first != chosen {
            put_layout(&mut dir, 0, H_DIRS, &dirs);
            self.journal.commit(dev, &[(DIR_BLOCK, dir)])?;
        }
        if second != chosen && tail_is_ours(dev, &bitmap) {
            put_tail(&mut bitmap, &dirs);
            // An older image gains its copy; a device that may not be written stays as it is.
            match self.journal.commit(dev, &[(BITMAP_BLOCK, bitmap)]) {
                Err(e) if e != StorageError::Unauthorized => return Err(e.into()),
                _ => {}
            }
        }
        // A further block that was zeroed lost its entries; named again, it can be used again.
        for (k, &at) in dirs.iter().enumerate().take(dir_count(&dirs)).skip(1) {
            if self.journal.read(dev, at)? == [0u8; BLOCK_SIZE] {
                self.journal
                    .commit(dev, &[(at, Self::empty_dir_block(k))])?;
            }
        }
        Ok(())
    }

    fn empty_dir_block(k: usize) -> [u8; BLOCK_SIZE] {
        let mut b = [0u8; BLOCK_SIZE];
        put64(&mut b, 0, DIR_MAGIC);
        put64(&mut b, 8, k as u64);
        b
    }

    /// The directory blocks: as the header names them, else as its copy does, else the first alone.
    fn dirs<D: BlockDevice>(&self, dev: &D) -> Result<Dirs, FsError> {
        let cap = Self::data_capacity(dev);
        let dir = self.journal.read(dev, DIR_BLOCK)?;
        if let Some(d) = layout(&dir, 0, H_DIRS, cap) {
            return Ok(d);
        }
        Ok(layout(&self.bitmap(dev)?, T_MAGIC, T_DIRS, cap).unwrap_or(ONE_DIR))
    }

    /// The first slot, in slot order, that `pred` takes. It is shown each slot number with its
    /// directory block and its index there; one that takes none visits them all. One block is held
    /// at a time and nothing is allocated, so a lookup reads at most [`MAX_DIR_BLOCKS`] blocks
    /// past the header.
    fn find_where<D: BlockDevice>(
        &self,
        dev: &D,
        mut pred: impl FnMut(usize, &[u8; BLOCK_SIZE], usize) -> bool,
    ) -> Result<Option<Hit>, FsError> {
        let dirs = self.dirs(dev)?;
        for (k, &at) in dirs.iter().enumerate().take(dir_count(&dirs)) {
            let buf = self.journal.read(dev, at)?;
            if !is_dir_block(&buf, k) {
                continue;
            }
            if let Some(i) = (1..SLOTS).find(|&i| pred(k * SLOTS + i, &buf, i)) {
                let slot = k * SLOTS + i;
                return Ok(Some(Hit { slot, at, i, buf }));
            }
        }
        Ok(None)
    }

    /// The live entry called `name`.
    fn named<D: BlockDevice>(&self, dev: &D, name: &str) -> Result<Option<Hit>, FsError> {
        self.find_where(dev, |_, dir, i| Self::slot_is(dir, i, name))
    }

    /// The first slot not live, among those `allow` takes.
    fn free_where<D: BlockDevice>(
        &self,
        dev: &D,
        allow: impl Fn(usize) -> bool,
    ) -> Result<Option<usize>, FsError> {
        Ok(self
            .find_where(dev, |s, dir, i| !Self::slot_used(dir, i) && allow(s))?
            .map(|h| h.slot))
    }

    /// Set the bit of every block that is spoken for: the further directory blocks, and what each
    /// live entry outside `skip` claims (ADR-294). With `saturate` a nonsense extent claims all it
    /// reaches, which is right for deciding what must not be erased; without, it claims nothing,
    /// which is right for allocating, where it would claim the whole disk.
    fn claims<D: BlockDevice>(
        &self,
        dev: &D,
        skip: &[Option<usize>],
        saturate: bool,
        bitmap: &mut [u8; BLOCK_SIZE],
    ) -> Result<(), FsError> {
        let end = FILE_DATA_START + Self::data_capacity(dev);
        let mut mark = |from: usize, to: usize| {
            for block in from.max(FILE_DATA_START)..to.min(end) {
                Self::set_bit(bitmap, block - FILE_DATA_START, true);
            }
        };
        for &d in self.dirs(dev)?.iter().skip(1).filter(|&&d| d != 0) {
            mark(d, d + 1);
        }
        self.find_where(dev, |slot, dir, i| {
            if let Some((start, len)) = Self::slot_extent(dir, i) {
                if !skip.contains(&Some(slot)) && (saturate || extent_ok(dev, start, len)) {
                    mark(start, start.saturating_add(len.div_ceil(BLOCK_SIZE)));
                }
            }
            false
        })?;
        Ok(())
    }

    /// Take one more directory block, from the end of the data area so that first-fit extents are
    /// not cut up, in a transaction of its own that changes no name and no byte of an object.
    /// Refused, with nothing written, unless `reserve` blocks still fit afterwards.
    fn grow<D: BlockDevice>(&mut self, dev: &mut D, reserve: usize) -> Result<(), FsError> {
        let mut dirs = self.dirs(dev)?;
        let k = dir_count(&dirs);
        let mut bitmap = self.bitmap(dev)?;
        // Without the header's second copy the new block's only pointer could be lost.
        if k == MAX_DIR_BLOCKS || !tail_is_ours(dev, &bitmap) {
            return Err(FsError::NoSpace);
        }
        self.claims(dev, &[], false, &mut bitmap)?;
        let cap = Self::data_capacity(dev);
        let b = (0..cap)
            .rev()
            .find(|&b| !Self::bit(&bitmap, b))
            .ok_or(FsError::NoSpace)?;
        Self::set_bit(&mut bitmap, b, true);
        Self::find_extent(&bitmap, cap, reserve).ok_or(FsError::NoSpace)?;
        let mut header = self.journal.read(dev, DIR_BLOCK)?;
        let mut new = Self::empty_dir_block(k);
        // The records' copies were beside them for want of a second block: they move to it.
        if k == 1 {
            for (_, copy) in RECORDS {
                let copy = ObjectName::from(copy);
                if let Some(i) = (1..SLOTS).find(|&i| Self::field(&header, i) == copy) {
                    let at = i * SLOT..(i + 1) * SLOT;
                    new[at.clone()].copy_from_slice(&header[at.clone()]);
                    header[at].fill(0);
                }
            }
        }
        dirs[k] = FILE_DATA_START + b;
        put_layout(&mut header, 0, H_DIRS, &dirs);
        put_tail(&mut bitmap, &dirs);
        // Left set if the commit fails: the transaction may have reached its pivot.
        self.journal.fence = true;
        self.journal.commit(
            dev,
            &[(dirs[k], new), (BITMAP_BLOCK, bitmap), (DIR_BLOCK, header)],
        )?;
        Ok(())
    }

    /// Whether any slot looks like a live entry this format wrote: what tells a namespace with a
    /// lost header from a blank or foreign device.
    fn holds_an_entry<D: BlockDevice>(dev: &D, dir: &[u8; BLOCK_SIZE]) -> bool {
        (1..SLOTS).any(|slot| {
            let flags = le64(dir, slot * SLOT + E_FLAGS);
            let name = Self::field(dir, slot);
            (flags == F_USED || flags & (F_USED | F_SUM) == F_USED | F_SUM)
                && Self::well_named(&name)
                && Self::slot_extent(dir, slot).is_some_and(|(s, l)| extent_ok(dev, s, l))
        })
    }

    /// A name field as a writer leaves it: a valid name or a record copy's, NUL-padded.
    fn well_named(name: &ObjectName) -> bool {
        let end = name.0.iter().position(|&b| b == 0).unwrap_or(MAX_NAME);
        core::str::from_utf8(&name.0[..end]).is_ok_and(|n| valid_name(n) || is_copy(n))
            && name.0[end..].iter().all(|&b| b == 0)
    }

    /// The checksum of `hit`'s bytes started over `seed`'s name field, `None` when its extent is
    /// off the data area or cannot be read. Allocates nothing.
    fn sum_under<D: BlockDevice>(&self, dev: &D, hit: &Hit, seed: &Hit) -> Option<u64> {
        let (start, len) = Self::slot_extent(&hit.buf, hit.i)?;
        if !extent_ok(dev, start, len) {
            return None;
        }
        self.walk(dev, start, len, sum_start(&seed.buf, seed.i), |_, _| {})
            .ok()
    }

    /// Whether a live slot's bytes are what its entry says (or it records no checksum).
    fn intact<D: BlockDevice>(&self, dev: &D, hit: &Hit) -> bool {
        self.sum_under(dev, hit, hit)
            .is_some_and(|s| sum_matches(&hit.buf, hit.i, s) != Some(false))
    }

    /// Make record `i` and its copy agree, from whichever is good (ADR-312). The record wins when
    /// it is intact. Otherwise the copy is taken only if nothing left of the record says it is
    /// another generation; failing that nothing is written, and reads refuse the record.
    fn heal_record<D: BlockDevice>(&mut self, dev: &mut D, i: usize) -> Result<(), FsError> {
        let (name, copy) = RECORDS[i];
        let p = self.named(dev, name)?;
        let c = self.named(dev, copy)?.filter(|c| self.intact(dev, c));
        let len = |h: &Hit| Self::slot_extent(&h.buf, h.i).map(|(_, l)| l);
        let from = match p {
            Some(p) if self.intact(dev, &p) => {
                let witnessed = le64(&self.bitmap(dev)?, T_RECORDS) & (1 << i) != 0;
                let same = c.is_some_and(|c| {
                    len(&c) == len(&p) && self.sum_under(dev, &c, &p) == self.sum_under(dev, &p, &p)
                });
                if same && witnessed {
                    return Ok(());
                }
                p
            }
            p => {
                let Some(c) = c else {
                    return Ok(());
                };
                if let Some(p) = p {
                    // The record's entry is still there: the copy must be what its checksum
                    // covers, or byte for byte what its blocks hold. An older copy is neither.
                    let under = self.sum_under(dev, &c, &p);
                    let agrees = under.is_some_and(|s| sum_matches(&p.buf, p.i, s) == Some(true))
                        || (len(&p) == len(&c) && under == self.sum_under(dev, &p, &p));
                    if !agrees {
                        return Ok(());
                    }
                }
                c
            }
        };
        let (start, len) = Self::slot_extent(&from.buf, from.i).ok_or(FsError::Corrupt)?;
        let mut data = vec![0u8; len];
        self.walk(dev, start, len, 0, |off, b| {
            data[off..off + b.len()].copy_from_slice(b)
        })?;
        // A mount never grows the directory: that would change what an existing image is.
        self.put_record(dev, i, Some(&data), false)
    }

    /// Write record `i` and its copy (`None`: remove both), in ONE transaction. An old extent is
    /// erased and freed only when its bytes match its entry: a damaged entry's word frees nothing,
    /// and `repair` takes what is left. The copy goes in another directory block where one has
    /// room.
    fn put_record<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        i: usize,
        data: Option<&[u8]>,
        may_grow: bool,
    ) -> Result<(), FsError> {
        let names = [RECORDS[i].0, RECORDS[i].1];
        let body = data.unwrap_or_default();
        let nblocks = body.len().div_ceil(BLOCK_SIZE);
        if 2 * nblocks + 2 > MAX_ENTRIES {
            return Err(FsError::TooLarge);
        }
        if data.is_some() && may_grow {
            let (mut missing, mut free) = (2, 0);
            self.find_where(dev, |_, dir, i| {
                let f = Self::field(dir, i);
                if names.iter().any(|&n| f == ObjectName::from(n)) {
                    missing -= 1;
                } else if !Self::slot_used(dir, i) {
                    free += 1;
                }
                false
            })?;
            if free < missing {
                self.grow(dev, 2 * nblocks)?;
            }
        }
        // The slot each name has now, live or left by damage, and what it may give back.
        let (mut old, mut released) = ([None; 2], [None; 2]);
        for (k, name) in names.into_iter().enumerate() {
            let hit = match self.named(dev, name)? {
                Some(h) => Some(h),
                None => self.find_where(dev, |_, dir, i| {
                    Self::field(dir, i) == ObjectName::from(name)
                })?,
            };
            if let Some(h) = hit {
                old[k] = Some(h.slot);
                if Self::slot_used(&h.buf, h.i) && self.intact(dev, &h) {
                    released[k] = Self::slot_extent(&h.buf, h.i);
                }
            }
        }
        let mut bitmap = self.bitmap(dev)?;
        self.staging.clear();
        for (k, extent) in released.into_iter().enumerate() {
            let Some((start, len)) = extent else { continue };
            let mut others = [0u8; BLOCK_SIZE];
            self.claims(dev, &[old[k]], true, &mut others)?;
            for block in start..start + len.div_ceil(BLOCK_SIZE) {
                let b = block - FILE_DATA_START;
                if !Self::bit(&others, b) {
                    self.staging.push((block, [0u8; BLOCK_SIZE]));
                    Self::set_bit(&mut bitmap, b, false);
                }
            }
        }
        let mut new = [None; 2];
        if data.is_some() {
            self.claims(dev, &old, false, &mut bitmap)?;
            let first = match old[0] {
                Some(s) => s,
                None => self
                    .free_where(dev, |s| old[1] != Some(s))?
                    .ok_or(FsError::NoSpace)?,
            };
            let apart = |s: usize| s / SLOTS != first / SLOTS;
            let second = match old[1].filter(|&s| apart(s)) {
                Some(s) => s,
                None => match self.free_where(dev, |s| apart(s) && old[0] != Some(s))? {
                    Some(s) => s,
                    None => match old[1] {
                        Some(s) => s,
                        None => self
                            .free_where(dev, |s| s != first)?
                            .ok_or(FsError::NoSpace)?,
                    },
                },
            };
            new = [Some(first), Some(second)];
        }
        let dirs = self.dirs(dev)?;
        let mut entries = [None; 2];
        for (k, slot) in new.into_iter().enumerate() {
            let Some(slot) = slot else { continue };
            let cap = Self::data_capacity(dev);
            let first = Self::find_extent(&bitmap, cap, nblocks).ok_or(FsError::NoSpace)?;
            for n in 0..nblocks {
                let block = FILE_DATA_START + first + n;
                let mut blk = [0u8; BLOCK_SIZE];
                let off = n * BLOCK_SIZE;
                let end = core::cmp::min(off + BLOCK_SIZE, body.len());
                blk[..end - off].copy_from_slice(&body[off..end]);
                // A released block reused here is written once, with the new bytes.
                self.staging.retain(|&(b, _)| b != block);
                self.staging.push((block, blk));
                Self::set_bit(&mut bitmap, first + n, true);
            }
            entries[k] = Some((slot, FILE_DATA_START + first));
        }
        if tail_is_ours(dev, &bitmap) {
            put_tail(&mut bitmap, &dirs);
            let was = le64(&bitmap, T_RECORDS);
            let now = if data.is_some() {
                was | (1 << i)
            } else {
                was & !(1 << i)
            };
            put64(&mut bitmap, T_RECORDS, now);
        }
        self.staging.push((BITMAP_BLOCK, bitmap));
        // Each directory block that loses or gains an entry, written once.
        for (b, &at) in dirs.iter().enumerate().take(dir_count(&dirs)) {
            let here = |s: &usize| s / SLOTS == b;
            if !old.iter().chain(&new).flatten().any(here) {
                continue;
            }
            let mut dir = self.journal.read(dev, at)?;
            for slot in old.into_iter().flatten().filter(here) {
                dir[slot % SLOTS * SLOT..][..SLOT].fill(0);
            }
            for (k, entry) in entries.into_iter().enumerate() {
                if let Some((slot, start)) = entry.filter(|(s, _)| here(s)) {
                    put_entry(&mut dir, slot % SLOTS, names[k], start, body);
                }
            }
            self.staging.push((at, dir));
        }
        if self.staging.len() > MAX_ENTRIES {
            return Err(FsError::TooLarge);
        }
        self.journal.commit(dev, &self.staging)?;
        Ok(())
    }

    /// What a lookup of a name with no live entry answers. A machine record that was written and
    /// is now gone, with its copy unusable, is damaged and not absent: absent would mean the
    /// machine has no accounts (ADR-312).
    fn missing<D: BlockDevice>(&self, dev: &D, name: &str) -> FsError {
        let Some(i) = record_index(name) else {
            return FsError::NotFound;
        };
        let (name, copy) = RECORDS[i];
        let left = self.find_where(dev, |_, dir, i| {
            let f = Self::field(dir, i);
            f == ObjectName::from(name) || f == ObjectName::from(copy)
        });
        let witnessed = self.bitmap(dev).map_or(true, |b| {
            le64(&b, T_MAGIC) == FS_MAGIC && le64(&b, T_RECORDS) & (1 << i) != 0
        });
        if !matches!(left, Ok(None)) || witnessed {
            FsError::Damaged(name.into())
        } else {
            FsError::NotFound
        }
    }

    fn bitmap<D: BlockDevice>(&self, dev: &D) -> Result<[u8; BLOCK_SIZE], FsError> {
        Ok(self.journal.read(dev, BITMAP_BLOCK)?)
    }

    fn decode(dir: &[u8; BLOCK_SIZE], slot: usize) -> Option<DirEntry> {
        let off = slot * SLOT;
        if le64(dir, off + E_FLAGS) & F_USED == 0 {
            return None;
        }
        let raw = &dir[off + E_NAME..off + E_NAME + MAX_NAME];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(MAX_NAME);
        let name = core::str::from_utf8(&raw[..end]).ok()?;
        Some(DirEntry {
            name: String::from(name),
            start: le64(dir, off + E_START) as usize,
            len: le64(dir, off + E_LEN) as usize,
        })
    }

    /// Every live entry, streamed to a callback IN PLACE — no `Vec`, no `String` (ADR-089). The
    /// console lists the namespace on demand, and a listing that allocates is a command that costs
    /// memory on a heap that never frees. `list` stays for callers that want to keep the answer.
    pub fn for_each<D: BlockDevice>(
        &self,
        dev: &D,
        mut f: impl FnMut(&str, usize, usize),
    ) -> Result<(), FsError> {
        self.find_where(dev, |_, dir, slot| {
            if Self::slot_used(dir, slot) {
                let off = slot * SLOT;
                let raw = &dir[off + E_NAME..off + E_NAME + MAX_NAME];
                let end = raw.iter().position(|&b| b == 0).unwrap_or(MAX_NAME);
                if let Some(name) = core::str::from_utf8(&raw[..end])
                    .ok()
                    .filter(|n| !is_copy(n))
                {
                    f(
                        name,
                        le64(dir, off + E_START) as usize,
                        le64(dir, off + E_LEN) as usize,
                    );
                }
            }
            false
        })?;
        Ok(())
    }

    /// Every live name, in slot order.
    pub fn list<D: BlockDevice>(&self, dev: &D) -> Result<Vec<DirEntry>, FsError> {
        let mut out = Vec::new();
        self.find_where(dev, |_, dir, i| {
            if let Some(e) = Self::decode(dir, i).filter(|e| !is_copy(&e.name)) {
                out.push(e);
            }
            false
        })?;
        Ok(out)
    }

    /// Look one name up without reading its contents.
    pub fn stat<D: BlockDevice>(&self, dev: &D, name: &str) -> Result<DirEntry, FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        let hit = self.named(dev, name)?.ok_or(FsError::NotFound)?;
        Self::decode(&hit.buf, hit.i).ok_or(FsError::NotFound)
    }

    /// Is `slot` live, and is its name exactly `name`? Read IN PLACE (ADR-088): `decode` builds
    /// an owning `DirEntry` with a `String`, which is right for `list`/`stat` (the caller keeps
    /// the answer) and wrong for a lookup that scans up to `MAX_FILES` slots on every write — on
    /// a heap that never frees, a scan that allocates is a write that costs memory.
    fn slot_is(dir: &[u8; BLOCK_SIZE], slot: usize, name: &str) -> bool {
        let off = slot * SLOT;
        if le64(dir, off + E_FLAGS) & F_USED == 0 {
            return false;
        }
        let raw = &dir[off + E_NAME..off + E_NAME + MAX_NAME];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(MAX_NAME);
        raw[..end] == *name.as_bytes()
    }

    fn slot_used(dir: &[u8; BLOCK_SIZE], slot: usize) -> bool {
        le64(dir, slot * SLOT + E_FLAGS) & F_USED != 0
    }

    /// A live slot's extent (start block, length) WITHOUT its name — the half of `decode` the
    /// write path needs, and the half that costs nothing (ADR-088).
    fn slot_extent(dir: &[u8; BLOCK_SIZE], slot: usize) -> Option<(usize, usize)> {
        if !Self::slot_used(dir, slot) {
            return None;
        }
        let off = slot * SLOT;
        Some((
            le64(dir, off + E_START) as usize,
            le64(dir, off + E_LEN) as usize,
        ))
    }

    fn bit(bitmap: &[u8; BLOCK_SIZE], b: usize) -> bool {
        bitmap[b / 8] & (1 << (b % 8)) != 0
    }

    fn set_bit(bitmap: &mut [u8; BLOCK_SIZE], b: usize, on: bool) {
        let mask = 1u8 << (b % 8);
        if on {
            bitmap[b / 8] |= mask;
        } else {
            bitmap[b / 8] &= !mask;
        }
    }

    /// First-fit contiguous run of `count` free data blocks, as a bitmap-relative index.
    fn find_extent(bitmap: &[u8; BLOCK_SIZE], capacity: usize, count: usize) -> Option<usize> {
        if count == 0 {
            return Some(0);
        }
        let mut run = 0usize;
        for b in 0..capacity {
            if Self::bit(bitmap, b) {
                run = 0;
                continue;
            }
            run += 1;
            if run == count {
                return Some(b + 1 - count);
            }
        }
        None
    }

    /// Free data blocks on the device (bitmap-derived, so it reflects the last committed transaction).
    pub fn free_blocks<D: BlockDevice>(&self, dev: &D) -> Result<usize, FsError> {
        let bitmap = self.bitmap(dev)?;
        let cap = Self::data_capacity(dev);
        Ok((0..cap).filter(|&b| !Self::bit(&bitmap, b)).count())
    }

    /// Create `name` holding `data`, as ONE transaction: the data blocks, the bitmap and the directory
    /// all land together or not at all. Refuses a duplicate name, a bad name, an object above
    /// [`MAX_FILE_BYTES`], a full directory, and a device with no contiguous extent large enough.
    pub fn create<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        name: &str,
        data: &[u8],
    ) -> Result<(), FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        if data.len() > MAX_FILE_BYTES {
            return Err(FsError::TooLarge);
        }
        if self.named(dev, name)?.is_some() {
            return Err(FsError::Exists);
        }
        if let Some(i) = record_index(name) {
            return self.put_record(dev, i, Some(data), true);
        }
        let nblocks = data.len().div_ceil(BLOCK_SIZE);
        let slot = match self.free_where(dev, |_| true)? {
            Some(s) => s,
            None => {
                self.grow(dev, nblocks)?;
                self.free_where(dev, |_| true)?.ok_or(FsError::NoSpace)?
            }
        };
        let at = self.dirs(dev)?[slot / SLOTS];
        let mut dir = self.journal.read(dev, at)?;
        let mut bitmap = self.bitmap(dev)?;
        let cap = Self::data_capacity(dev);
        self.claims(dev, &[], false, &mut bitmap)?;
        let first = Self::find_extent(&bitmap, cap, nblocks).ok_or(FsError::NoSpace)?;

        // The data blocks (zero-padded to the block size — a short tail never leaks adjacent bytes).
        let Filesystem { journal, staging } = self;
        staging.clear();
        let updates = staging;
        for i in 0..nblocks {
            let mut blk = [0u8; BLOCK_SIZE];
            let off = i * BLOCK_SIZE;
            let end = core::cmp::min(off + BLOCK_SIZE, data.len());
            blk[..end - off].copy_from_slice(&data[off..end]);
            updates.push((FILE_DATA_START + first + i, blk));
            Self::set_bit(&mut bitmap, first + i, true);
        }
        put_entry(&mut dir, slot % SLOTS, name, FILE_DATA_START + first, data);

        updates.push((BITMAP_BLOCK, bitmap));
        updates.push((at, dir));
        journal.commit(dev, updates)?;
        Ok(())
    }

    /// Replace `name`'s contents, as ONE transaction. Creates the name if it does not exist yet.
    ///
    /// This exists because "remove then create" is TWO transactions, and a crash between them leaves
    /// the name **gone** — data loss where the object had merely been updated. One transaction carries
    /// the new data blocks, the old blocks zeroed (erase on delete, ADR-033), the bitmap and the
    /// directory, so a crash leaves either the old contents or the new ones, never neither.
    ///
    /// Because the transaction must hold both extents, the bound is tighter than [`create`]'s: old
    /// blocks + new blocks + 2 must fit [`MAX_ENTRIES`], and a request above that is refused with
    /// [`FsError::TooLarge`] rather than split.
    ///
    /// [`create`]: Filesystem::create
    pub fn replace<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        name: &str,
        data: &[u8],
    ) -> Result<(), FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        if let Some(i) = record_index(name) {
            return self.put_record(dev, i, Some(data), true);
        }
        let Some(Hit {
            slot,
            at,
            i,
            buf: mut dir,
        }) = self.named(dev, name)?
        else {
            return self.create(dev, name, data); // nothing to replace
        };
        let (old_start, old_len) = Self::slot_extent(&dir, i).ok_or(FsError::Corrupt)?;
        let old_blocks = old_len.div_ceil(BLOCK_SIZE);
        if !extent_ok(dev, old_start, old_len) {
            return Err(FsError::Corrupt);
        }
        let new_blocks = data.len().div_ceil(BLOCK_SIZE);
        if new_blocks + old_blocks + 2 > MAX_ENTRIES {
            return Err(FsError::TooLarge);
        }

        // Free the old extent in a WORKING copy of the bitmap first, so the new extent may reuse those
        // very blocks — an in-place update of the same size is then the common, cheap case.
        let mut bitmap = self.bitmap(dev)?;
        let mut others = [0u8; BLOCK_SIZE];
        self.claims(dev, &[Some(slot)], true, &mut others)?;
        let old_first = old_start - FILE_DATA_START;
        for b in old_first..old_first + old_blocks {
            if !Self::bit(&others, b) {
                Self::set_bit(&mut bitmap, b, false);
            }
        }
        self.claims(dev, &[Some(slot)], false, &mut bitmap)?;
        let cap = Self::data_capacity(dev);
        let first = match Self::find_extent(&bitmap, cap, new_blocks) {
            Some(f) => f,
            None => return Err(FsError::NoSpace), // nothing written: the bitmap copy is discarded
        };

        let Filesystem { journal, staging } = self;
        staging.clear();
        let updates = staging;
        // Old blocks the new extent does NOT reuse are erased in this same transaction.
        for i in 0..old_blocks {
            let b = old_first + i;
            if (b < first || b >= first + new_blocks) && !Self::bit(&others, b) {
                updates.push((FILE_DATA_START + b, [0u8; BLOCK_SIZE]));
            }
        }
        for i in 0..new_blocks {
            let mut blk = [0u8; BLOCK_SIZE];
            let off = i * BLOCK_SIZE;
            let end = core::cmp::min(off + BLOCK_SIZE, data.len());
            blk[..end - off].copy_from_slice(&data[off..end]);
            updates.push((FILE_DATA_START + first + i, blk));
            Self::set_bit(&mut bitmap, first + i, true);
        }
        put_entry(&mut dir, i, name, FILE_DATA_START + first, data);

        updates.push((BITMAP_BLOCK, bitmap));
        updates.push((at, dir));
        journal.commit(dev, updates)?;
        Ok(())
    }

    /// Read `name`'s contents. Refuses an entry whose extent does not lie on the device (`Corrupt`)
    /// rather than reading whatever is at that offset, and bytes that do not match the entry's
    /// checksum (`Damaged`).
    pub fn read<D: BlockDevice>(&self, dev: &D, name: &str) -> Result<Vec<u8>, FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        let Hit { i, buf: dir, .. } = self
            .named(dev, name)?
            .ok_or_else(|| self.missing(dev, name))?;
        let (start, len) = Self::slot_extent(&dir, i).ok_or(FsError::Corrupt)?;
        if !extent_ok(dev, start, len) {
            return Err(FsError::Corrupt);
        }
        // The extent is contiguous, so its whole blocks are one run read (ADR-248): a device that
        // moves several blocks per request answers in a few requests instead of one per block. The
        // vector is exactly the object's size (a command that returns data costs its data,
        // ADR-089); the last, partial block comes through a stack buffer.
        let mut out = Vec::with_capacity(len);
        let whole = len / BLOCK_SIZE;
        out.resize(whole * BLOCK_SIZE, 0);
        if whole > 0 {
            self.journal.read_run(dev, start, &mut out)?;
        }
        if whole < len.div_ceil(BLOCK_SIZE) {
            let blk = self.journal.read(dev, start + whole)?;
            out.extend_from_slice(&blk[..len - whole * BLOCK_SIZE]);
        }
        if sum_matches(&dir, i, fnv1a(sum_start(&dir, i), &out)) == Some(false) {
            return Err(FsError::Damaged(name.into()));
        }
        Ok(out)
    }

    /// Copy `name`'s bytes into `out` without allocating (ADR-207): the directory lookup reads the
    /// slot in place (no `DirEntry` and its `String`), and the data blocks stream into `out`.
    /// Returns the object's FULL length; when that exceeds `out`, only `out.len()` bytes were
    /// copied, so a caller always learns that it was cut and by how much.
    ///
    /// The whole object is read and verified even when `out` takes only its start (ADR-288), so
    /// what a caller gets is a prefix of an object that matched. A damaged one leaves zeros.
    pub fn read_into<D: BlockDevice>(
        &self,
        dev: &D,
        name: &str,
        out: &mut [u8],
    ) -> Result<usize, FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        let Hit { i, buf: dir, .. } = self
            .named(dev, name)?
            .ok_or_else(|| self.missing(dev, name))?;
        let (start, len) = Self::slot_extent(&dir, i).ok_or(FsError::Corrupt)?;
        if !extent_ok(dev, start, len) {
            return Err(FsError::Corrupt);
        }
        let want = core::cmp::min(len, out.len());
        let walked = self.walk(dev, start, len, sum_start(&dir, i), |off, bytes| {
            if off < want {
                let take = core::cmp::min(bytes.len(), want - off);
                out[off..off + take].copy_from_slice(&bytes[..take]);
            }
        });
        // Nothing unverified stays in the caller's buffer, whether the device or the sum failed.
        let verdict = walked.and_then(|sum| match sum_matches(&dir, i, sum) {
            Some(false) => Err(FsError::Damaged(name.into())),
            _ => Ok(len),
        });
        if verdict.is_err() {
            out[..want].fill(0);
        }
        verdict
    }

    /// Stream an extent's `len` bytes block by block, giving each piece and its offset to `f`, and
    /// return `sum` carried over all of them. The extent must have passed [`extent_ok`].
    fn walk<D: BlockDevice>(
        &self,
        dev: &D,
        start: usize,
        len: usize,
        mut sum: u64,
        mut f: impl FnMut(usize, &[u8]),
    ) -> Result<u64, FsError> {
        for i in 0..len.div_ceil(BLOCK_SIZE) {
            let blk = self.journal.read(dev, start + i)?;
            let off = i * BLOCK_SIZE;
            let bytes = &blk[..core::cmp::min(BLOCK_SIZE, len - off)];
            sum = fnv1a(sum, bytes);
            f(off, bytes);
        }
        Ok(sum)
    }

    /// Check the whole namespace and report each problem, changing nothing and allocating nothing
    /// (ADR-288): the header, every live entry's name, extent and checksum, extents that overlap,
    /// and the bitmap against the extents in both directions.
    pub fn fsck<D: BlockDevice>(
        &self,
        dev: &D,
        report: impl FnMut(Problem),
    ) -> Result<FsckSummary, FsError> {
        Ok(self.check(dev, report)?.0)
    }

    /// Rebuild the block map from the live entries (ADR-294). No directory entry and no live
    /// object's block is written. A block returned to the free map is zeroed in the same
    /// transaction that frees it (ADR-308), [`ERASE_PER_COMMIT`] blocks to a transaction, so at
    /// every crash point it is either still marked used or already erased. Every problem [`fsck`](Self::fsck) would
    /// report is reported; any but a wrong bit in the block map refuses the repair, because then
    /// it is not known which blocks are owned.
    pub fn repair<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        mut report: impl FnMut(Problem),
    ) -> Result<Repair, FsError> {
        let mut blockers = 0;
        let (_, owned) = self.check(dev, |p| {
            if !matches!(p, Problem::Unallocated(_) | Problem::Leaked { .. }) {
                blockers += 1;
            }
            report(p);
        })?;
        if blockers > 0 {
            return Ok(Repair::Refused { blockers });
        }
        let mut bitmap = self.bitmap(dev)?;
        let cap = Self::data_capacity(dev);
        let (mut freed, mut claimed) = (0, 0);
        // Owned blocks first: they go with the first transaction, whatever else it carries.
        for b in 0..MAX_DATA_BLOCKS {
            if Self::bit(&owned, b) && !Self::bit(&bitmap, b) {
                Self::set_bit(&mut bitmap, b, true);
                claimed += 1;
            }
        }
        let Filesystem { journal, staging } = self;
        staging.clear();
        for b in 0..MAX_DATA_BLOCKS {
            if !Self::bit(&bitmap, b) || Self::bit(&owned, b) {
                continue;
            }
            Self::set_bit(&mut bitmap, b, false);
            freed += 1;
            // A bit past the end of the device names no block, so there is nothing to erase.
            if b < cap {
                staging.push((FILE_DATA_START + b, [0u8; BLOCK_SIZE]));
                if staging.len() == ERASE_PER_COMMIT {
                    staging.push((BITMAP_BLOCK, bitmap));
                    journal.commit(dev, staging)?;
                    staging.clear();
                }
            }
        }
        // What is left, unless the last full transaction already carried the final map.
        if freed + claimed > 0
            && (!staging.is_empty() || journal.read(dev, BITMAP_BLOCK)? != bitmap)
        {
            staging.push((BITMAP_BLOCK, bitmap));
            journal.commit(dev, staging)?;
        }
        Ok(Repair::Done { freed, claimed })
    }

    /// The name field of an entry slot, live or not, damaged or not (ADR-304).
    pub fn slot_name<D: BlockDevice>(
        &self,
        dev: &D,
        slot: usize,
    ) -> Result<Option<ObjectName>, FsError> {
        Ok(self
            .find_where(dev, |s, _, _| s == slot)?
            .map(|h| Self::field(&h.buf, h.i)))
    }

    /// Remove one damaged directory entry, by slot, in ONE transaction of one block (ADR-304).
    /// The slot must be one this call's own `fsck` pass judges damaged. Only the directory is
    /// written: the entry's extent is what may be wrong, so no block is freed or erased on its
    /// word. [`repair`](Self::repair) returns the blocks once nothing else blocks it.
    pub fn drop_damaged<D: BlockDevice>(
        &mut self,
        dev: &mut D,
        slot: usize,
    ) -> Result<Dropped, FsError> {
        let (sum, _) = self.check(dev, |_| {})?;
        if !sum.damaged.has(slot) {
            return Ok(Dropped::Refused);
        }
        let Some(Hit {
            at,
            i,
            buf: mut dir,
            ..
        }) = self.find_where(dev, |s, _, _| s == slot)?
        else {
            return Ok(Dropped::Refused);
        };
        let off = i * SLOT;
        let done = Dropped::Done {
            name: Self::field(&dir, i),
            start: le64(&dir, off + E_START),
            len: le64(&dir, off + E_LEN),
            live: Self::slot_used(&dir, i),
        };
        dir[off..off + SLOT].fill(0);
        self.journal.commit(dev, &[(at, dir)])?;
        Ok(done)
    }

    /// A slot's name field, as it is on the device.
    fn field(dir: &[u8; BLOCK_SIZE], slot: usize) -> ObjectName {
        let mut n = [0u8; MAX_NAME];
        n.copy_from_slice(&dir[slot * SLOT + E_NAME..slot * SLOT + E_NAME + MAX_NAME]);
        ObjectName(n)
    }

    /// The pass behind `fsck` and `repair`: the summary, and the block map the live entries claim.
    fn check<D: BlockDevice>(
        &self,
        dev: &D,
        mut report: impl FnMut(Problem),
    ) -> Result<(FsckSummary, [u8; BLOCK_SIZE]), FsError> {
        let header = self.journal.read(dev, DIR_BLOCK)?;
        let bitmap = self.bitmap(dev)?;
        let dirs = self.dirs(dev)?;
        let mut owned = [0u8; BLOCK_SIZE];
        let mut sum = FsckSummary::default();
        let mut found = |p: Problem| {
            sum.problems += 1;
            report(p);
        };
        let (mut objects, mut unchecked) = (0, 0);
        if layout(&header, 0, H_DIRS, Self::data_capacity(dev)).is_none() {
            found(Problem::Header);
        }
        let mut damaged = SlotSet::default();
        let mut trust = [TRUST_NONE; LAST_SLOT + 1];
        for (k, &at) in dirs.iter().enumerate().take(dir_count(&dirs)) {
            let dir = self.journal.read(dev, at)?;
            if k > 0 {
                if !Self::bit(&bitmap, at - FILE_DATA_START) {
                    found(Problem::Unallocated(DIR_NAME.into()));
                }
                Self::set_bit(&mut owned, at - FILE_DATA_START, true);
            }
            if !is_dir_block(&dir, k) {
                found(Problem::Directory { block: at });
                continue;
            }
            for i in 1..SLOTS {
                let slot = k * SLOTS + i;
                let Some((start, len)) = Self::slot_extent(&dir, i) else {
                    if dir[i * SLOT..(i + 1) * SLOT].iter().any(|&b| b != 0) {
                        found(Problem::Residue { slot });
                        damaged.insert(slot);
                    }
                    continue;
                };
                let name = Self::field(&dir, i);
                let end = name.0.iter().position(|&b| b == 0).unwrap_or(MAX_NAME);
                if !core::str::from_utf8(&name.0[..end]).is_ok_and(is_copy) {
                    objects += 1;
                }
                if !Self::well_named(&name) {
                    found(Problem::Name { slot });
                    damaged.insert(slot);
                }
                let twin = self.find_where(dev, |s, d, j| {
                    s < slot && Self::slot_used(d, j) && Self::field(d, j) == name
                })?;
                if twin.is_some() {
                    found(Problem::Duplicate(name));
                }
                let blocks = len.div_ceil(BLOCK_SIZE);
                if !extent_ok(dev, start, len)
                    || dirs[1..]
                        .iter()
                        .any(|&d| d != 0 && start <= d && d < start + blocks)
                {
                    found(Problem::Extent(name));
                    damaged.insert(slot);
                    continue;
                }
                let first = start - FILE_DATA_START;
                // An empty object owns no block, so it can overlap nothing.
                let other = self.find_where(dev, |s, d, j| {
                    s < slot
                        && Self::slot_extent(d, j).is_some_and(|(o, l)| {
                            blocks > 0
                                && l > 0
                                && extent_ok(dev, o, l)
                                && o < start + blocks
                                && start < o + l.div_ceil(BLOCK_SIZE)
                        })
                })?;
                if let Some(other) = other {
                    found(Problem::Overlap(Self::field(&other.buf, other.i), name));
                }
                if (first..first + blocks).any(|b| !Self::bit(&bitmap, b)) {
                    found(Problem::Unallocated(name));
                }
                for b in first..first + blocks {
                    Self::set_bit(&mut owned, b, true);
                }
                match self.walk(dev, start, len, sum_start(&dir, i), |_, _| {}) {
                    Ok(s) => match sum_matches(&dir, i, s) {
                        None => {
                            unchecked += 1;
                            trust[slot] = TRUST_UNCHECKED;
                        }
                        Some(true) => trust[slot] = TRUST_VERIFIED,
                        Some(false) => {
                            found(Problem::Damaged(name));
                            damaged.insert(slot);
                        }
                    },
                    Err(_) => {
                        found(Problem::Unreadable(name));
                        damaged.insert(slot);
                    }
                }
            }
        }
        let leaked = |b: usize| Self::bit(&bitmap, b) && !Self::bit(&owned, b);
        let mut b = 0;
        while b < MAX_DATA_BLOCKS {
            if !leaked(b) {
                b += 1;
                continue;
            }
            let first = b;
            while b < MAX_DATA_BLOCKS && leaked(b) {
                b += 1;
            }
            found(Problem::Leaked {
                first: FILE_DATA_START + first,
                last: FILE_DATA_START + b - 1,
            });
        }
        sum.objects = objects;
        sum.unchecked = unchecked;
        // Two entries that share a name or a block: the fault is the less trusted one's, and
        // either's when they are trusted alike (ADR-304).
        for (k, &at) in dirs.iter().enumerate().take(dir_count(&dirs)) {
            let dir = self.journal.read(dev, at)?;
            if !is_dir_block(&dir, k) {
                continue;
            }
            for i in (1..SLOTS).filter(|&i| Self::slot_used(&dir, i)) {
                let b = k * SLOTS + i;
                self.find_where(dev, |a, other, j| {
                    if a >= b {
                        return true;
                    }
                    if !Self::slot_used(other, j) {
                        return false;
                    }
                    let shared = Self::field(other, j) == Self::field(&dir, i)
                        || match (Self::slot_extent(other, j), Self::slot_extent(&dir, i)) {
                            (Some((s, l)), Some((o, m))) => {
                                l > 0
                                    && m > 0
                                    && extent_ok(dev, s, l)
                                    && extent_ok(dev, o, m)
                                    && s < o + m.div_ceil(BLOCK_SIZE)
                                    && o < s + l.div_ceil(BLOCK_SIZE)
                            }
                            _ => false,
                        };
                    if shared {
                        if trust[a] <= trust[b] {
                            damaged.insert(a);
                        }
                        if trust[b] <= trust[a] {
                            damaged.insert(b);
                        }
                    }
                    false
                })?;
            }
        }
        sum.damaged = damaged;
        Ok((sum, owned))
    }

    /// Remove `name`, as ONE transaction: its data blocks are overwritten with zeros (erase on
    /// delete — the storage twin of ADR-033), its bitmap bits are cleared, and its directory slot is
    /// freed. A crash leaves either the whole object or none of it.
    pub fn remove<D: BlockDevice>(&mut self, dev: &mut D, name: &str) -> Result<(), FsError> {
        if !valid_name(name) {
            return Err(FsError::BadName);
        }
        if let Some(i) = record_index(name) {
            self.named(dev, name)?.ok_or(FsError::NotFound)?;
            return self.put_record(dev, i, None, false);
        }
        let Hit {
            slot,
            at,
            i,
            buf: mut dir,
        } = self.named(dev, name)?.ok_or(FsError::NotFound)?;
        let (e_start, e_len) = Self::slot_extent(&dir, i).ok_or(FsError::Corrupt)?;
        let nblocks = e_len.div_ceil(BLOCK_SIZE);
        if !extent_ok(dev, e_start, e_len) {
            return Err(FsError::Corrupt);
        }
        let mut bitmap = self.bitmap(dev)?;
        let first = e_start - FILE_DATA_START;
        let mut others = [0u8; BLOCK_SIZE];
        self.claims(dev, &[Some(slot)], true, &mut others)?;

        let Filesystem { journal, staging } = self;
        staging.clear();
        let updates = staging;
        for b in first..first + nblocks {
            if !Self::bit(&others, b) {
                updates.push((FILE_DATA_START + b, [0u8; BLOCK_SIZE])); // erase on delete
                Self::set_bit(&mut bitmap, b, false);
            }
        }
        let off = i * SLOT;
        dir[off..off + SLOT].fill(0);

        updates.push((BITMAP_BLOCK, bitmap));
        updates.push((at, dir));
        journal.commit(dev, updates)?;
        Ok(())
    }
}

/// A device wrapper that fails after `allow` successful mutations — the crash the journal exists to
/// survive, expressed as a device error so the same proof runs on an emulated RAM disk and on a real
/// driver, in-kernel, with no host support. Reads always succeed (a crash does not corrupt reads).
pub struct FaultDevice<'a, D: BlockDevice> {
    dev: &'a mut D,
    allow: usize,
    used: usize,
}

impl<'a, D: BlockDevice> FaultDevice<'a, D> {
    /// Wrap `dev`, letting the first `allow` write/flush operations through and failing every one
    /// after that.
    pub fn new(dev: &'a mut D, allow: usize) -> Self {
        FaultDevice {
            dev,
            allow,
            used: 0,
        }
    }

    /// Mutations attempted so far (including the one that failed).
    pub fn used(&self) -> usize {
        self.used
    }

    fn tick(&mut self) -> Result<(), StorageError> {
        self.used += 1;
        if self.used > self.allow {
            return Err(StorageError::Device);
        }
        Ok(())
    }
}

impl<D: BlockDevice> BlockDevice for FaultDevice<'_, D> {
    fn num_blocks(&self) -> usize {
        self.dev.num_blocks()
    }
    fn read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        self.dev.read_block(idx, buf)
    }
    fn write_block(&mut self, idx: usize, buf: &[u8]) -> Result<(), StorageError> {
        self.tick()?;
        self.dev.write_block(idx, buf)
    }
    fn flush(&mut self) -> Result<(), StorageError> {
        self.tick()?;
        self.dev.flush()
    }
}

/// Where the commit pivot falls, in device mutations, for a `create` of `nblocks` data blocks.
///
/// `create` performs `u = nblocks + 2` journal writes (data + bitmap + directory), a flush, the
/// commit-record write, a flush, then `u` home writes and a flush. Returns
/// `(before_pivot, after_pivot)`: allowing `before_pivot` mutations kills the create just before its
/// commit record exists (so nothing is committed), and allowing `after_pivot` kills it just after the
/// record is durable but before any home block is updated (so recovery must replay it).
pub fn create_ops(nblocks: usize) -> (usize, usize) {
    let u = nblocks + 2;
    (u + 1, u + 3)
}

/// The arch-independent filesystem invariant suite (REQ-FS-001), reported through a caller-supplied
/// logger exactly like [`crate::selftest::run`]. It runs against ANY [`BlockDevice`] — the emulated
/// RAM disk every target has, and the real virtio-blk device on a target that has one — so the same
/// named behaviors are proved on every CPU and, where a disk exists, over a real driver.
///
/// The device is REFORMATTED: this is a destructive suite, meant for a scratch device.
/// Returns the number of invariants proved, or `(index, name)` of the first that failed.
pub fn selftest_on<D: BlockDevice, F: FnMut(usize, bool, &str)>(
    dev: &mut D,
    mut log: F,
) -> Result<usize, (usize, &'static str)> {
    let mut n = 0usize;
    macro_rules! check {
        ($name:expr, $cond:expr) => {{
            n += 1;
            let ok = $cond;
            log(n, ok, $name);
            if !ok {
                return Err((n, $name));
            }
        }};
    }
    const FIRST: &str = "fs: a formatted device mounts and is empty";
    const REPAIRS: &str = "fs: a damaged block map is detected and repaired, no object touched";

    // 1. A formatted device mounts, and names nothing.
    if Filesystem::format(dev).is_err() {
        log(1, false, FIRST);
        return Err((1, FIRST));
    }
    let mut fs = match Filesystem::mount(dev) {
        Ok(fs) => fs,
        Err(_) => {
            log(1, false, FIRST);
            return Err((1, FIRST));
        }
    };
    check!(FIRST, fs.list(dev).map(|l| l.is_empty()) == Ok(true));

    // 2. A created object reads back byte for byte (including a partial tail block).
    let body: Vec<u8> = (0..(BLOCK_SIZE + 7)).map(|i| (i % 251) as u8).collect();
    check!(
        "fs: a created object reads back byte for byte",
        fs.create(dev, "alpha", &body).is_ok() && fs.read(dev, "alpha").as_deref() == Ok(&body[..])
    );

    // 3. Names are unique.
    check!(
        "fs: creating a duplicate name is refused (names are unique)",
        fs.create(dev, "alpha", b"other") == Err(FsError::Exists)
    );

    // 4. A malformed name never reaches the device.
    check!(
        "fs: a malformed name is refused (empty, over-long, or reserved byte)",
        fs.create(dev, "", b"x") == Err(FsError::BadName)
            && fs.create(dev, "a/b", b"x") == Err(FsError::BadName)
            && fs.stat(dev, "").is_err()
    );

    // 5. An absent name is a refusal, not an empty read.
    check!(
        "fs: reading an absent name is refused",
        fs.read(dev, "missing") == Err(FsError::NotFound)
    );

    // 6. Two objects never share a data block.
    let beta: Vec<u8> = (0..(2 * BLOCK_SIZE)).map(|i| (i % 97) as u8).collect();
    let mut disjoint = fs.create(dev, "beta", &beta).is_ok();
    if disjoint {
        match (fs.stat(dev, "alpha"), fs.stat(dev, "beta")) {
            (Ok(a), Ok(b)) => {
                disjoint = a.start + a.blocks() <= b.start || b.start + b.blocks() <= a.start;
            }
            _ => disjoint = false,
        }
    }
    check!("fs: two objects never share a data block", disjoint);

    // 7. Removal returns the blocks to the free map — exactly the ones the object held.
    let free_before = fs.free_blocks(dev).unwrap_or(0);
    let (beta_start, beta_blocks) = match fs.stat(dev, "beta") {
        Ok(e) => (e.start, e.blocks()),
        Err(_) => (0, 0),
    };
    let removed = beta_blocks > 0 && fs.remove(dev, "beta").is_ok();
    check!(
        "fs: removing an object returns exactly its blocks to the free map",
        removed
            && fs.free_blocks(dev) == Ok(free_before + beta_blocks)
            && fs.read(dev, "beta") == Err(FsError::NotFound)
    );

    // 8. Erase on delete: the freed blocks carry none of the object's bytes.
    let mut erased = beta_blocks > 0;
    for i in 0..beta_blocks {
        let mut blk = [0u8; BLOCK_SIZE];
        if dev.read_block(beta_start + i, &mut blk).is_err() || blk.iter().any(|&b| b != 0) {
            erased = false;
            break;
        }
    }
    check!(
        "fs: a deleted object's blocks carry no bytes of it (erased on delete)",
        erased
    );

    // 9. An object too large for one transaction is refused, not truncated.
    let big = vec![0xABu8; MAX_FILE_BYTES + 1];
    check!(
        "fs: an object too large for one transaction is refused",
        fs.create(dev, "huge", &big) == Err(FsError::TooLarge)
            && fs.read(dev, "huge") == Err(FsError::NotFound)
    );

    // 10. All durable state is on the device: a fresh mount sees the same namespace.
    let listed = fs.list(dev).unwrap_or_default();
    let remounted = match Filesystem::mount(dev) {
        Ok(fs2) => fs2.list(dev).unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    check!(
        "fs: the namespace survives a remount (all durable state is on the device)",
        !listed.is_empty() && listed == remounted
    );

    // 11. A create that dies BEFORE its commit record changes nothing.
    let before = fs.list(dev).unwrap_or_default();
    let free_pre = fs.free_blocks(dev).unwrap_or(0);
    let (pre_pivot, post_pivot) = create_ops(1);
    {
        // The already-mounted `fs` drives the faulty device, so the fault budget counts the create's
        // own mutations only — a fresh mount would spend some of it replaying the last transaction.
        let mut faulty = FaultDevice::new(dev, pre_pivot);
        let _ = fs.create(&mut faulty, "torn-early", &[0x5Au8; 16]);
    }
    let (after, free_post) = match Filesystem::mount(dev) {
        Ok(fs2) => (
            fs2.list(dev).unwrap_or_default(),
            fs2.free_blocks(dev).unwrap_or(usize::MAX),
        ),
        Err(_) => (Vec::new(), usize::MAX),
    };
    check!(
        "fs: a create that dies before its commit record leaves the namespace unchanged",
        after == before && free_post == free_pre
    );

    // 12. A create that dies AFTER its commit record is completed by the next mount (replayed).
    {
        let mut faulty = FaultDevice::new(dev, post_pivot);
        let _ = fs.create(&mut faulty, "torn-late", &[0x77u8; 16]);
    }
    let replayed = match Filesystem::mount(dev) {
        Ok(fs2) => fs2.read(dev, "torn-late").as_deref() == Ok(&[0x77u8; 16][..]),
        Err(_) => false,
    };
    check!(
        "fs: a create that dies after its commit record is completed by the next mount",
        replayed
    );

    // 13. Replace is an UPDATE, not a delete plus a create: the name is continuously present.
    let v1: Vec<u8> = (0..(BLOCK_SIZE + 3)).map(|i| (i % 89) as u8).collect();
    let v2: Vec<u8> = (0..(2 * BLOCK_SIZE - 5)).map(|i| (i % 71) as u8).collect();
    check!(
        "fs: replacing an object's contents updates it in one transaction",
        fs.create(dev, "mutable", &v1).is_ok()
            && fs.read(dev, "mutable").as_deref() == Ok(&v1[..])
            && fs.replace(dev, "mutable", &v2).is_ok()
            && fs.read(dev, "mutable").as_deref() == Ok(&v2[..])
            && fs
                .list(dev)
                .map(|l| l.iter().filter(|e| e.name == "mutable").count())
                == Ok(1)
    );

    // 14/15. Where a replace's commit pivot falls depends on whether the new extent reuses the old
    //     blocks, which depends on the live free map — so it is MEASURED, not predicted: one run over a
    //     device that never faults reports the total mutation count, and `u` follows from the protocol
    //     (u journal writes, flush, record, flush, u home writes, flush). `other` has the same length as
    //     the current contents, so the free layout — and therefore `u` — is identical on every run.
    let other: Vec<u8> = v2.iter().map(|b| b ^ 0xFF).collect();
    let total = {
        let mut counting = FaultDevice::new(dev, usize::MAX);
        let _ = fs.replace(&mut counting, "mutable", &other);
        counting.used()
    };
    let u = total.saturating_sub(3) / 2;
    let _ = fs.replace(dev, "mutable", &v2); // back to the OLD contents

    // 14. A replace that dies before its commit record keeps the OLD contents — not nothing. This is
    //     the reason replace exists: "remove then create" would leave the name GONE at this crash point.
    {
        let mut faulty = FaultDevice::new(dev, u + 1);
        let _ = fs.replace(&mut faulty, "mutable", &other);
    }
    let survived = match Filesystem::mount(dev) {
        Ok(fs2) => fs2.read(dev, "mutable").as_deref() == Ok(&v2[..]),
        Err(_) => false,
    };
    check!(
        "fs: a replace that dies before its commit record keeps the OLD contents (never nothing)",
        total > 3 && survived
    );

    // 15. A replace that dies after its commit record is completed by the next mount — the NEW contents.
    {
        let mut faulty = FaultDevice::new(dev, u + 3);
        let _ = fs.replace(&mut faulty, "mutable", &other);
    }
    let finished = match Filesystem::mount(dev) {
        Ok(fs2) => fs2.read(dev, "mutable").as_deref() == Ok(&other[..]),
        Err(_) => false,
    };
    check!(
        "fs: a replace that dies after its commit record is completed by the next mount",
        finished
    );

    // 16/17. Damage to the block map (ADR-294), injected on this scratch device behind the
    //     filesystem's back: one owned block marked free, and the last block marked used.
    let fs = Filesystem::mount(dev);
    let target = fs.as_ref().ok().and_then(|f| f.stat(dev, "mutable").ok());
    let mut good = [0u8; BLOCK_SIZE];
    let ready = dev.read_block(BITMAP_BLOCK, &mut good).is_ok();
    let (Ok(mut fs), Some(target), true) = (fs, target, ready) else {
        log(n + 1, false, REPAIRS);
        return Err((n + 1, REPAIRS));
    };
    let mut bad = good;
    let own = target.start - FILE_DATA_START;
    Filesystem::set_bit(&mut bad, own, false);
    let leak = Filesystem::data_capacity(dev) - 1;
    Filesystem::set_bit(&mut bad, leak, true);
    let leak = FILE_DATA_START + leak;
    let injected = dev.write_block(BITMAP_BLOCK, &bad).is_ok()
        && dev.write_block(leak, &[0xA5; BLOCK_SIZE]).is_ok();
    let repaired = fs.repair(dev, |_| {});
    let mut now = [0u8; BLOCK_SIZE];
    check!(
        REPAIRS,
        injected
            && repaired
                == Ok(Repair::Done {
                    freed: 1,
                    claimed: 1
                })
            && dev.read_block(BITMAP_BLOCK, &mut now).is_ok()
            && now == good
            // The returned block is erased before it can be reused (ADR-308).
            && dev.read_block(leak, &mut now).is_ok()
            && now == [0u8; BLOCK_SIZE]
            && fs.fsck(dev, |_| {}).map(|s| s.problems) == Ok(0)
            && fs.read(dev, "mutable").as_deref() == Ok(&other[..])
    );

    // A damaged object on top of the damaged map: the truth is unknown, so nothing is written.
    let mut blk = [0u8; BLOCK_SIZE];
    let mut injected = dev.read_block(target.start, &mut blk).is_ok();
    blk[0] ^= 1;
    injected &= dev.write_block(target.start, &blk).is_ok();
    injected &= dev.write_block(BITMAP_BLOCK, &bad).is_ok();
    let refused = fs.repair(dev, |_| {});
    let mut kept = [0u8; BLOCK_SIZE];
    check!(
        "fs: repair of a namespace with a damaged object is refused and writes nothing",
        injected
            && refused == Ok(Repair::Refused { blockers: 1 })
            && fs.read(dev, "mutable") == Err(FsError::Damaged("mutable".into()))
            && dev.read_block(BITMAP_BLOCK, &mut now).is_ok()
            && now == bad
            && dev.read_block(target.start, &mut kept).is_ok()
            && kept == blk
    );
    // Leave the device as it was found.
    blk[0] ^= 1;
    let _ = dev.write_block(target.start, &blk);
    let _ = dev.write_block(BITMAP_BLOCK, &good);

    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::MemBlockDevice;

    #[test]
    fn suite_holds_on_a_ram_disk() {
        let mut dev = MemBlockDevice::new(FILE_DATA_START + 256);
        let n = selftest_on(&mut dev, |_, _, _| {}).expect("every fs invariant holds");
        assert_eq!(n, 17);
    }
}
