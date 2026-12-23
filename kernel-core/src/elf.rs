//! Which ELF64 executables this kernel will run, judged without touching hardware (ADR-201).
//!
//! A program reaches the machine as bytes in the namespace. Before a single byte is mapped, this
//! module decides whether those bytes describe a program the target can place: an ELF64,
//! little-endian, `ET_EXEC` image for THIS CPU, with exactly one loadable segment that is readable
//! and executable but never writable, sitting at the target's user code address and no larger than
//! one page, entered inside itself. Everything else is refused by name. The judgement is total on
//! any byte slice: every read is bounds-checked, every sum checked.
//!
//! [`build`] is the other half: it writes the smallest image [`judge`] accepts around a code blob,
//! so the machine can seed a real program into its own namespace without a cross toolchain.
//! ponytail: one segment, no relocations, no data segment, one page; a userland crate built by a
//! cross toolchain is the upgrade path once every CI runner carries the three bare-metal targets.

use alloc::vec::Vec;

/// The CPUs this kernel boots on, by their ELF `e_machine` numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Machine {
    Aarch64,
    Riscv64,
    X86_64,
}

impl Machine {
    /// `EM_AARCH64` 183, `EM_RISCV` 243, `EM_X86_64` 62.
    pub const fn e_machine(self) -> u16 {
        match self {
            Machine::Aarch64 => 183,
            Machine::Riscv64 => 243,
            Machine::X86_64 => 62,
        }
    }
}

/// Where a target places a program: its CPU and the one user code page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub machine: Machine,
    pub code_va: u64,
    /// How many pages of code the target reserves for a program (ADR-211). The data page sits
    /// above them, so this is also the distance from `code_va` to the program's stack.
    pub code_pages: u64,
    /// Where a program's writable data page goes (ADR-210), above its stack page: the three pages
    /// stay contiguous, so one range check still covers a program's whole address space.
    pub data_va: u64,
    /// How many pages of writable data the target reserves for a program above `data_va`
    /// (ADR-214): its `.data` and `.bss` together may be up to this many pages.
    pub data_pages: u64,
}

/// A program the target can place: the segment's bytes from the file, where they go, and where
/// execution starts. Bytes past `code.len()` up to the page are zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placement<'a> {
    pub code: &'a [u8],
    pub vaddr: u64,
    pub entry: u64,
    /// The writable segment's file bytes (ADR-210), empty when the program has no data segment.
    /// Bytes past `data.len()` up to `data_memsz` are zero (`.bss`).
    pub data: &'a [u8],
    /// How many bytes of the data page the program declared, `data.len()` included.
    pub data_memsz: u64,
}

/// Why bytes are not a program this machine runs. Each renders to a line an operator can act on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Shorter than an ELF64 header.
    TooShort,
    /// No `\x7fELF` magic.
    NotElf,
    /// Not ELFCLASS64, not little-endian, or not version 1.
    NotElf64Le,
    /// Not `ET_EXEC` (shared objects and relocatables need a loader this kernel does not have).
    NotExecutable,
    /// Built for another CPU; carries the `e_machine` found.
    WrongMachine(u16),
    /// The program-header table is malformed or runs past the file.
    BadHeaderTable,
    /// Not exactly one `PT_LOAD` segment.
    SegmentCount,
    /// The segment is writable and executable at once.
    WritableAndExecutable,
    /// The segment is not executable.
    NotExecutableSegment,
    /// The segment is not at the target's user code address, or its offset and address disagree
    /// modulo the alignment.
    WrongAddress,
    /// The segment's memory is larger than one page, or its file part larger than its memory.
    TooLarge,
    /// The segment's file bytes run past the end of the file.
    OutsideFile,
    /// The entry point is not inside the segment's file bytes.
    EntryOutside,
}

impl Refusal {
    pub const fn describe(self) -> &'static str {
        match self {
            Refusal::TooShort => "shorter than an ELF64 header",
            Refusal::NotElf => "not an ELF image",
            Refusal::NotElf64Le => "not a 64-bit little-endian ELF",
            Refusal::NotExecutable => "not an ET_EXEC executable",
            Refusal::WrongMachine(_) => "built for another CPU",
            Refusal::BadHeaderTable => "malformed program-header table",
            Refusal::SegmentCount => "not exactly one loadable segment",
            Refusal::WritableAndExecutable => "a segment is writable and executable",
            Refusal::NotExecutableSegment => "the segment is not executable",
            Refusal::WrongAddress => "the segment is not at this machine's user code address",
            Refusal::TooLarge => "the segment is larger than one page",
            Refusal::OutsideFile => "the segment runs past the end of the file",
            Refusal::EntryOutside => "the entry point is outside the segment",
        }
    }
}

const PAGE: u64 = 4096;
const EHDR: usize = 64;
const PHDR: usize = 56;
const ET_EXEC: u16 = 2;
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        b.get(off..off.checked_add(2)?)?.try_into().ok()?,
    ))
}
fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        b.get(off..off.checked_add(4)?)?.try_into().ok()?,
    ))
}
fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        b.get(off..off.checked_add(8)?)?.try_into().ok()?,
    ))
}

/// Decide whether `bytes` is a program `target` can place, and where.
pub fn judge(bytes: &[u8], target: Target) -> Result<Placement<'_>, Refusal> {
    if bytes.get(..4) != Some(b"\x7fELF".as_slice()) {
        return Err(Refusal::NotElf);
    }
    if bytes.len() < EHDR {
        return Err(Refusal::TooShort);
    }
    if bytes[4] != 2 || bytes[5] != 1 || bytes[6] != 1 {
        return Err(Refusal::NotElf64Le);
    }
    let bad = Refusal::BadHeaderTable;
    if u16_at(bytes, 16).ok_or(bad)? != ET_EXEC {
        return Err(Refusal::NotExecutable);
    }
    let machine = u16_at(bytes, 18).ok_or(bad)?;
    if machine != target.machine.e_machine() {
        return Err(Refusal::WrongMachine(machine));
    }
    let entry = u64_at(bytes, 24).ok_or(bad)?;
    let phoff = usize::try_from(u64_at(bytes, 32).ok_or(bad)?).map_err(|_| bad)?;
    if usize::from(u16_at(bytes, 54).ok_or(bad)?) != PHDR {
        return Err(bad);
    }
    let phnum = usize::from(u16_at(bytes, 56).ok_or(bad)?);
    let table_end = phnum
        .checked_mul(PHDR)
        .and_then(|n| n.checked_add(phoff))
        .ok_or(bad)?;
    if table_end > bytes.len() {
        return Err(bad);
    }

    // One executable segment, and at most one writable one (ADR-210). A third, or two of either,
    // is refused: the machine gives a program exactly these pages.
    let mut load = None;
    let mut data = None;
    for i in 0..phnum {
        let ph = phoff + i * PHDR;
        if u32_at(bytes, ph).ok_or(bad)? != PT_LOAD {
            continue;
        }
        let flags = u32_at(bytes, ph + 4).ok_or(bad)?;
        if flags & PF_W != 0 && flags & PF_X != 0 {
            return Err(Refusal::WritableAndExecutable);
        }
        let slot = if flags & PF_W != 0 {
            &mut data
        } else {
            &mut load
        };
        if slot.is_some() {
            return Err(Refusal::SegmentCount);
        }
        *slot = Some(ph);
    }
    let ph = load.ok_or(Refusal::SegmentCount)?;
    let flags = u32_at(bytes, ph + 4).ok_or(bad)?;
    if flags & PF_X == 0 || flags & PF_R == 0 {
        return Err(Refusal::NotExecutableSegment);
    }
    let offset = u64_at(bytes, ph + 8).ok_or(bad)?;
    let vaddr = u64_at(bytes, ph + 16).ok_or(bad)?;
    let filesz = u64_at(bytes, ph + 32).ok_or(bad)?;
    let memsz = u64_at(bytes, ph + 40).ok_or(bad)?;
    let align = u64_at(bytes, ph + 48).ok_or(bad)?;
    if vaddr != target.code_va || (align > 1 && offset % align != vaddr % align) {
        return Err(Refusal::WrongAddress);
    }
    if memsz > target.code_pages * PAGE || filesz > memsz {
        return Err(Refusal::TooLarge);
    }
    let start = usize::try_from(offset).map_err(|_| Refusal::OutsideFile)?;
    let end = start
        .checked_add(filesz as usize)
        .ok_or(Refusal::OutsideFile)?;
    let code = bytes.get(start..end).ok_or(Refusal::OutsideFile)?;
    if entry < vaddr || entry >= vaddr + filesz {
        return Err(Refusal::EntryOutside);
    }
    // The writable segment, if the program declared one: readable, not executable, at the target's
    // data address, at most the target's data pages (ADR-214), its file bytes inside the file.
    let (data, data_memsz) = match data {
        None => (&bytes[..0], 0),
        Some(ph) => {
            let flags = u32_at(bytes, ph + 4).ok_or(bad)?;
            if flags & PF_R == 0 || flags & PF_X != 0 {
                return Err(Refusal::NotExecutableSegment);
            }
            let offset = u64_at(bytes, ph + 8).ok_or(bad)?;
            let dvaddr = u64_at(bytes, ph + 16).ok_or(bad)?;
            let filesz = u64_at(bytes, ph + 32).ok_or(bad)?;
            let memsz = u64_at(bytes, ph + 40).ok_or(bad)?;
            let align = u64_at(bytes, ph + 48).ok_or(bad)?;
            if dvaddr != target.data_va || (align > 1 && offset % align != dvaddr % align) {
                return Err(Refusal::WrongAddress);
            }
            if memsz > PAGE * target.data_pages || filesz > memsz {
                return Err(Refusal::TooLarge);
            }
            let start = usize::try_from(offset).map_err(|_| Refusal::OutsideFile)?;
            let end = start
                .checked_add(filesz as usize)
                .ok_or(Refusal::OutsideFile)?;
            (bytes.get(start..end).ok_or(Refusal::OutsideFile)?, memsz)
        }
    };
    Ok(Placement {
        code,
        vaddr,
        entry,
        data,
        data_memsz,
    })
}

/// The smallest image [`judge`] accepts: header, one program header, then `code`, all in one
/// read+execute segment loaded at `target.code_va` from file offset 0, entered at the first byte of
/// `code`. `code` plus the 120 header bytes must fit in one page.
pub fn build(target: Target, code: &[u8]) -> Vec<u8> {
    let head = (EHDR + PHDR) as u64;
    let total = head + code.len() as u64;
    let mut b = Vec::with_capacity(total as usize);
    // e_ident: magic, ELFCLASS64, ELFDATA2LSB, EV_CURRENT, System V ABI, padding.
    b.extend_from_slice(b"\x7fELF");
    b.extend_from_slice(&[2, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    b.extend_from_slice(&ET_EXEC.to_le_bytes());
    b.extend_from_slice(&target.machine.e_machine().to_le_bytes());
    b.extend_from_slice(&1u32.to_le_bytes()); // e_version
    b.extend_from_slice(&(target.code_va + head).to_le_bytes()); // e_entry
    b.extend_from_slice(&(EHDR as u64).to_le_bytes()); // e_phoff
    b.extend_from_slice(&0u64.to_le_bytes()); // e_shoff
    b.extend_from_slice(&0u32.to_le_bytes()); // e_flags
    b.extend_from_slice(&(EHDR as u16).to_le_bytes()); // e_ehsize
    b.extend_from_slice(&(PHDR as u16).to_le_bytes()); // e_phentsize
    b.extend_from_slice(&1u16.to_le_bytes()); // e_phnum
    b.extend_from_slice(&[0; 6]); // e_shentsize, e_shnum, e_shstrndx
    b.extend_from_slice(&PT_LOAD.to_le_bytes());
    b.extend_from_slice(&(PF_R | PF_X).to_le_bytes());
    b.extend_from_slice(&0u64.to_le_bytes()); // p_offset
    b.extend_from_slice(&target.code_va.to_le_bytes()); // p_vaddr
    b.extend_from_slice(&target.code_va.to_le_bytes()); // p_paddr
    b.extend_from_slice(&total.to_le_bytes()); // p_filesz
    b.extend_from_slice(&total.to_le_bytes()); // p_memsz
    b.extend_from_slice(&PAGE.to_le_bytes()); // p_align
    b.extend_from_slice(code);
    b
}

/// Is `machine`'s hand-assembled code, as `build` lays it out, entered at this offset?
pub const BUILD_ENTRY_OFFSET: u64 = (EHDR + PHDR) as u64;

/// Hostile programs for REQ-SEC-006 (ADR-325). Each uses the floating-point or vector unit once
/// and then exits with what it got, so one that exits at all has reached registers it must not.
/// The order matters to the reader: the second writes [`FP_PROGRAM_MARK`], the third reads after it.
pub fn fp_probes(machine: Machine) -> &'static [&'static [u8]] {
    match machine {
        // <probe>; mov x8, #3; svc #0; b .
        Machine::Aarch64 => {
            macro_rules! probe {
                ($($b:expr),+) => {
                    &[$($b),+, 0x68, 0x00, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4, 0x00, 0x00, 0x00, 0x14]
                };
            }
            &[
                probe!(0x00, 0x00, 0x66, 0x9e),                         // fmov x0, d0
                probe!(0xa0, 0x0a, 0x80, 0xd2, 0x00, 0x00, 0x67, 0x9e), // mov x0, #0x55; fmov d0, x0
                probe!(0x00, 0x00, 0x66, 0x9e),                         // fmov x0, d0
                probe!(0x00, 0x3c, 0x18, 0x4e),                         // umov x0, v0.d[1]
                probe!(0x00, 0x44, 0x3b, 0xd5),                         // mrs x0, fpcr
                probe!(0x20, 0x44, 0x3b, 0xd5),                         // mrs x0, fpsr
            ]
        }
        // <probe>; li a7, 3; ecall; j .
        Machine::Riscv64 => {
            macro_rules! probe {
                ($($b:expr),+) => {
                    &[$($b),+, 0x93, 0x08, 0x30, 0x00, 0x73, 0x00, 0x00, 0x00, 0x6f, 0x00, 0x00, 0x00]
                };
            }
            &[
                probe!(0x53, 0x05, 0x00, 0xe2), // fmv.x.d a0, f0
                probe!(0x13, 0x05, 0x50, 0x05, 0x53, 0x00, 0x05, 0xf2), // li a0, 0x55; fmv.d.x f0, a0
                probe!(0x53, 0x05, 0x00, 0xe2),                         // fmv.x.d a0, f0
                probe!(0x73, 0x25, 0x30, 0x00),                         // frcsr a0
            ]
        }
        // <probe>; mov eax, 3; int 0x80; jmp .
        Machine::X86_64 => {
            macro_rules! probe {
                ($($b:expr),+) => {
                    &[$($b),+, 0xb8, 0x03, 0x00, 0x00, 0x00, 0xcd, 0x80, 0xeb, 0xfe]
                };
            }
            &[
                probe!(0x66, 0x48, 0x0f, 0x7e, 0xc7), // movq rdi, xmm0
                // mov edi, 0x55; movq xmm0, rdi
                probe!(0xbf, 0x55, 0x00, 0x00, 0x00, 0x66, 0x48, 0x0f, 0x6e, 0xc7),
                probe!(0x66, 0x48, 0x0f, 0x7e, 0xc7), // movq rdi, xmm0
                probe!(0x48, 0x0f, 0x7e, 0xc7),       // movq rdi, mm0
                // fstp qword [rsp-8]; mov rdi, [rsp-8]
                probe!(0xdd, 0x5c, 0x24, 0xf8, 0x48, 0x8b, 0x7c, 0x24, 0xf8),
                // stmxcsr [rsp-8]; mov edi, [rsp-8]
                probe!(0x0f, 0xae, 0x5c, 0x24, 0xf8, 0x8b, 0x7c, 0x24, 0xf8),
                // vextractf128 xmm0, ymm0, 1; movq rdi, xmm0 -- the AVX upper half
                probe!(0xc4, 0xe3, 0x7d, 0x19, 0xc0, 0x01, 0x66, 0x48, 0x0f, 0x7e, 0xc7),
            ]
        }
    }
}

/// What the second of [`fp_probes`] writes into the first vector register.
pub const FP_PROGRAM_MARK: u64 = 0x55;
/// What the kernel plants in the registers before the probes run: an ordinary `f64` bit pattern,
/// so the x87 stack holds it unchanged.
pub const FP_KERNEL_CANARY: u64 = 0x4a1e_7e1a_5ec2_e701;

/// A register probe that must be refused by hardware rather than exit (ADR-330).
pub const PROBE_REFUSED: u64 = u64::MAX;

/// The register probes a target lays out in its image (REQ-SEC-007, ADR-330): records of
/// `[code length, expected]` as two `u64`, then the code, padded to 8 bytes. `expected` is the
/// status the program must exit with, or [`PROBE_REFUSED`]. A record that does not fit ends the
/// walk, so a damaged table yields fewer probes and never reads past itself.
pub fn register_probes(mut blob: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    core::iter::from_fn(move || {
        let word = |at: usize| Some(u64::from_le_bytes(blob.get(at..at + 8)?.try_into().ok()?));
        let (len, expected) = (usize::try_from(word(0)?).ok()?, word(8)?);
        let code = blob.get(16..16usize.checked_add(len)?)?;
        blob = blob.get(16 + len.next_multiple_of(8)..).unwrap_or(&[]);
        Some((expected, code))
    })
}

/// Whether a probe saw only what it may: it exited with `expected`, or was refused where that is
/// what [`PROBE_REFUSED`] asks.
pub fn probe_held(expected: u64, exited: bool, status: u64, terminated: bool) -> bool {
    if expected == PROBE_REFUSED {
        terminated && !exited
    } else {
        exited && !terminated && status == expected
    }
}

/// The program every machine seeds as `hello` (ADR-201, ADR-204): write [`HELLO_LINE`] to the
/// console with `SYS_WRITE_CONSOLE`, sum 1..=10 in user mode, then exit with the sum, so the exit
/// status (55) is proof the code ran rather than merely loaded. The line sits right after the code
/// and is addressed PC-relative. Encodings checked against LLVM's assembler for each CPU.
pub fn hello_code(machine: Machine) -> &'static [u8] {
    match machine {
        // adr x0, line; mov x1, #21; mov x8, #12; svc #0;
        // mov x0,#0; mov x1,#10; 1: add x0,x0,x1; subs x1,x1,#1; b.ne 1b; mov x8,#3; svc #0; b .
        Machine::Aarch64 => &[
            0x80, 0x01, 0x00, 0x10, 0xa1, 0x02, 0x80, 0xd2, 0x88, 0x01, 0x80, 0xd2, 0x01, 0x00,
            0x00, 0xd4, 0x00, 0x00, 0x80, 0xd2, 0x41, 0x01, 0x80, 0xd2, 0x00, 0x00, 0x01, 0x8b,
            0x21, 0x04, 0x00, 0xf1, 0xc1, 0xff, 0xff, 0x54, 0x68, 0x00, 0x80, 0xd2, 0x01, 0x00,
            0x00, 0xd4, 0x00, 0x00, 0x00, 0x14, b'h', b'e', b'l', b'l', b'o', b' ', b'f', b'r',
            b'o', b'm', b' ', b'u', b's', b'e', b'r', b' ', b'm', b'o', b'd', b'e', b'\n',
        ],
        // auipc a0,0; addi a0,a0,52; li a1,21; li a7,12; ecall;
        // li a0,0; li a1,10; 1: add a0,a0,a1; addi a1,a1,-1; bnez a1,1b; li a7,3; ecall; j .
        Machine::Riscv64 => &[
            0x17, 0x05, 0x00, 0x00, 0x13, 0x05, 0x45, 0x03, 0x93, 0x05, 0x50, 0x01, 0x93, 0x08,
            0xc0, 0x00, 0x73, 0x00, 0x00, 0x00, 0x13, 0x05, 0x00, 0x00, 0x93, 0x05, 0xa0, 0x00,
            0x33, 0x05, 0xb5, 0x00, 0x93, 0x85, 0xf5, 0xff, 0xe3, 0x9c, 0x05, 0xfe, 0x93, 0x08,
            0x30, 0x00, 0x73, 0x00, 0x00, 0x00, 0x6f, 0x00, 0x00, 0x00, b'h', b'e', b'l', b'l',
            b'o', b' ', b'f', b'r', b'o', b'm', b' ', b'u', b's', b'e', b'r', b' ', b'm', b'o',
            b'd', b'e', b'\n',
        ],
        // lea rdi,[rip+line]; mov esi,21; mov eax,12; int 0x80;
        // xor edi,edi; mov ecx,10; 2: add rdi,rcx; dec rcx; jnz 2b; mov eax,3; int 0x80; jmp .
        Machine::X86_64 => &[
            0x48, 0x8d, 0x3d, 0x24, 0x00, 0x00, 0x00, 0xbe, 0x15, 0x00, 0x00, 0x00, 0xb8, 0x0c,
            0x00, 0x00, 0x00, 0xcd, 0x80, 0x31, 0xff, 0xb9, 0x0a, 0x00, 0x00, 0x00, 0x48, 0x01,
            0xcf, 0x48, 0xff, 0xc9, 0x75, 0xf8, 0xb8, 0x03, 0x00, 0x00, 0x00, 0xcd, 0x80, 0xeb,
            0xfe, b'h', b'e', b'l', b'l', b'o', b' ', b'f', b'r', b'o', b'm', b' ', b'u', b's',
            b'e', b'r', b' ', b'm', b'o', b'd', b'e', b'\n',
        ],
    }
}

/// A program that calls `SYS_WRITE_CONSOLE(addr, len)` twice and exits with the second call's
/// return (ADR-204): the boot suite's probe of the write path's refusals and bound. `addr` and `len`
/// are two 64-bit words at the end of the code, loaded PC-relative (8-aligned at `code_va + 120`).
pub fn writer_code(machine: Machine, addr: u64, len: u64) -> Vec<u8> {
    let template: &[u8] = match machine {
        // ldr x0, a; ldr x1, l; mov x8, #12; svc #0 (twice); mov x8, #3; svc #0; b .; nop; a; l
        Machine::Aarch64 => &[
            0x80, 0x01, 0x00, 0x58, 0xa1, 0x01, 0x00, 0x58, 0x88, 0x01, 0x80, 0xd2, 0x01, 0x00,
            0x00, 0xd4, 0x00, 0x01, 0x00, 0x58, 0x21, 0x01, 0x00, 0x58, 0x88, 0x01, 0x80, 0xd2,
            0x01, 0x00, 0x00, 0xd4, 0x68, 0x00, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4, 0x00, 0x00,
            0x00, 0x14, 0x1f, 0x20, 0x03, 0xd5,
        ],
        // auipc t0,0; addi t0,t0,56; (ld a0,0(t0); ld a1,8(t0); li a7,12; ecall) x2;
        // li a7,3; ecall; j .; nop; a; l
        Machine::Riscv64 => &[
            0x97, 0x02, 0x00, 0x00, 0x93, 0x82, 0x82, 0x03, 0x03, 0xb5, 0x02, 0x00, 0x83, 0xb5,
            0x82, 0x00, 0x93, 0x08, 0xc0, 0x00, 0x73, 0x00, 0x00, 0x00, 0x03, 0xb5, 0x02, 0x00,
            0x83, 0xb5, 0x82, 0x00, 0x93, 0x08, 0xc0, 0x00, 0x73, 0x00, 0x00, 0x00, 0x93, 0x08,
            0x30, 0x00, 0x73, 0x00, 0x00, 0x00, 0x6f, 0x00, 0x00, 0x00, 0x13, 0x00, 0x00, 0x00,
        ],
        // (mov rdi,[rip+a]; mov rsi,[rip+l]; mov eax,12; int 0x80) x2; mov rdi,rax; mov eax,3;
        // int 0x80; jmp .; nop; a; l
        Machine::X86_64 => &[
            0x48, 0x8b, 0x3d, 0x31, 0x00, 0x00, 0x00, 0x48, 0x8b, 0x35, 0x32, 0x00, 0x00, 0x00,
            0xb8, 0x0c, 0x00, 0x00, 0x00, 0xcd, 0x80, 0x48, 0x8b, 0x3d, 0x1c, 0x00, 0x00, 0x00,
            0x48, 0x8b, 0x35, 0x1d, 0x00, 0x00, 0x00, 0xb8, 0x0c, 0x00, 0x00, 0x00, 0xcd, 0x80,
            0x48, 0x89, 0xc7, 0xb8, 0x03, 0x00, 0x00, 0x00, 0xcd, 0x80, 0xeb, 0xfe, 0x66, 0x90,
        ],
    };
    let mut code = template.to_vec();
    code.extend_from_slice(&addr.to_le_bytes());
    code.extend_from_slice(&len.to_le_bytes());
    code
}

/// A program that calls `SYS_WRITE_CONSOLE(its own first byte, len)` `count` times and exits with
/// 0 (ADR-204): the boot suite's measure that the write path allocates nothing per call. `count`
/// and `len` are two 64-bit words at the end of the code, loaded PC-relative.
pub fn loop_writer_code(machine: Machine, count: u64, len: u64) -> Vec<u8> {
    let template: &[u8] = match machine {
        // 0: ldr x9, n; 1: adr x0, 0b; ldr x1, l; mov x8, #12; svc #0; subs x9, x9, #1; b.ne 1b;
        // mov x0, #0; mov x8, #3; svc #0; b .; nop; n; l
        Machine::Aarch64 => &[
            0x89, 0x01, 0x00, 0x58, 0xe0, 0xff, 0xff, 0x10, 0x81, 0x01, 0x00, 0x58, 0x88, 0x01,
            0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4, 0x29, 0x05, 0x00, 0xf1, 0x61, 0xff, 0xff, 0x54,
            0x00, 0x00, 0x80, 0xd2, 0x68, 0x00, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4, 0x00, 0x00,
            0x00, 0x14, 0x1f, 0x20, 0x03, 0xd5,
        ],
        // 0: auipc t0,0; addi t0,t0,56; ld t1,0(t0); 1: auipc a0,0; addi a0,a0,-12; ld a1,8(t0);
        // li a7,12; ecall; addi t1,t1,-1; bnez t1,1b; li a0,0; li a7,3; ecall; j .; nop; n; l
        Machine::Riscv64 => &[
            0x97, 0x02, 0x00, 0x00, 0x93, 0x82, 0x82, 0x03, 0x03, 0xb3, 0x02, 0x00, 0x17, 0x05,
            0x00, 0x00, 0x13, 0x05, 0x45, 0xff, 0x83, 0xb5, 0x82, 0x00, 0x93, 0x08, 0xc0, 0x00,
            0x73, 0x00, 0x00, 0x00, 0x13, 0x03, 0xf3, 0xff, 0xe3, 0x14, 0x03, 0xfe, 0x13, 0x05,
            0x00, 0x00, 0x93, 0x08, 0x30, 0x00, 0x73, 0x00, 0x00, 0x00, 0x6f, 0x00, 0x00, 0x00,
        ],
        // 0: mov rbx,[rip+n]; 2: lea rdi,[rip+0b]; mov rsi,[rip+l]; mov eax,12; int 0x80; dec rbx;
        // jnz 2b; xor edi,edi; mov eax,3; int 0x80; jmp .; nop; n; l
        Machine::X86_64 => &[
            0x48, 0x8b, 0x1d, 0x29, 0x00, 0x00, 0x00, 0x48, 0x8d, 0x3d, 0xf2, 0xff, 0xff, 0xff,
            0x48, 0x8b, 0x35, 0x23, 0x00, 0x00, 0x00, 0xb8, 0x0c, 0x00, 0x00, 0x00, 0xcd, 0x80,
            0x48, 0xff, 0xcb, 0x75, 0xe6, 0x31, 0xff, 0xb8, 0x03, 0x00, 0x00, 0x00, 0xcd, 0x80,
            0xeb, 0xfe, 0x0f, 0x1f, 0x40, 0x00,
        ],
    };
    let mut code = template.to_vec();
    code.extend_from_slice(&count.to_le_bytes());
    code.extend_from_slice(&len.to_le_bytes());
    code
}

/// Longest argument string `run` hands a program (ADR-206): it lives at the top of the program's
/// stack page, so it must leave the page almost whole for the stack itself.
pub const MAX_ARGS: usize = 256;

/// What `hello` writes.
pub const HELLO_LINE: &[u8] = b"hello from user mode\n";

/// The program every machine seeds as `trap` (ADR-202): its first instruction is architecturally
/// undefined, so running it must cost exactly one task and never the machine.
pub fn trap_code(machine: Machine) -> &'static [u8] {
    match machine {
        // udf #0; b .
        Machine::Aarch64 => &[0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x14],
        // an all-zero word is defined to be illegal; j .
        Machine::Riscv64 => &[0x00, 0x00, 0x00, 0x00, 0x6f, 0x00, 0x00, 0x00],
        // ud2; jmp .
        Machine::X86_64 => &[0x0f, 0x0b, 0xeb, 0xfe],
    }
}

/// The program every machine seeds as `spin` (ADR-203): a branch to itself. It never yields and
/// never exits, so only the timer can end its slice, and only the slice budget can end it.
pub fn spin_code(machine: Machine) -> &'static [u8] {
    match machine {
        Machine::Aarch64 => &[0x00, 0x00, 0x00, 0x14], // b .
        Machine::Riscv64 => &[0x6f, 0x00, 0x00, 0x00], // j .
        Machine::X86_64 => &[0xeb, 0xfe],              // jmp .
    }
}

/// The status `hello` exits with.
pub const HELLO_STATUS: u64 = 55;
