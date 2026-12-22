//! NVMe block driver (REQ-DRV-009, ADR-223): the first storage driver for a device class that real
//! machines ship, not a paravirtual one. One namespace, one admin queue pair, one I/O queue pair,
//! one 4 KiB block per single command (PRP1 only) and several multi-block commands in flight for
//! a run read (ADR-291) or written (ADR-296), completions polled or interrupt-woken against a time budget.
//!
//! Every register offset, bit position and structure offset below is taken from the NVM Express
//! Base Specification (rev. 1.4/2.0 numbering, section named per constant) and cross-checked
//! against QEMU's `include/block/nvme.h`, the model the VM gates drive. Nothing is typed from
//! memory alone: a wrong offset here is a write to the wrong register of a real controller.
//!
//! The driver is generic over [`NvmeRegs`] (how the controller's BAR0 is reached) and
//! [`VirtioHal`] (frames, barrier, clock - the same seam virtio-blk uses), so the hosted tests
//! drive the IDENTICAL code against a simulated controller that can be told to misbehave.
//!
//! Fail-closed rules: a controller that never reports ready, reports fatal status, needs a page
//! size other than 4 KiB, has no NVM command set, or formats namespace 1 with metadata or an LBA
//! size that does not divide 4 KiB is refused at init. A completion whose command id, queue id or
//! status is wrong is an error, never data.

use core::cell::Cell;
use core::marker::PhantomData;
use core::ptr::{read_volatile, write_volatile};

use crate::devirq::{judge_run, IrqProbe};
use crate::dma::DmaRegistry;
use crate::storage::{BlockDevice, Journal, StorageError, BLOCK_SIZE};
use crate::virtioblk::{CompletionWait, VirtioHal};

// --- Controller registers (Base spec §3.1 "Controller Properties") -----------------------------
/// Controller Capabilities, 64-bit (§3.1.1).
pub const REG_CAP: usize = 0x00;
/// Version (§3.1.2).
pub const REG_VS: usize = 0x08;
/// Interrupt Mask Set (§3.1.3).
pub const REG_INTMS: usize = 0x0C;
/// Controller Configuration (§3.1.5).
pub const REG_CC: usize = 0x14;
/// Controller Status (§3.1.6).
pub const REG_CSTS: usize = 0x1C;
/// Admin Queue Attributes (§3.1.8).
pub const REG_AQA: usize = 0x24;
/// Admin Submission Queue base, 64-bit (§3.1.9).
pub const REG_ASQ: usize = 0x28;
/// Admin Completion Queue base, 64-bit (§3.1.10).
pub const REG_ACQ: usize = 0x30;
/// First doorbell (§3.1.24): SQ y tail at `0x1000 + 2y*(4<<DSTRD)`, CQ y head one stride later.
pub const REG_DOORBELL_BASE: usize = 0x1000;

// CAP fields (§3.1.1).
const CAP_MQES_MASK: u64 = 0xFFFF; // bits 15:0, zero-based max queue entries
const CAP_TO_SHIFT: u64 = 24; // bits 31:24, ready timeout in 500 ms units
const CAP_DSTRD_SHIFT: u64 = 32; // bits 35:32, doorbell stride 2^(2+DSTRD)
const CAP_CSS_NVM: u64 = 1 << 37; // CSS bit 0 (bits 44:37): NVM command set
const CAP_MPSMIN_SHIFT: u64 = 48; // bits 51:48, min page size 2^(12+MPSMIN)

// CC fields (§3.1.5).
const CC_EN: u32 = 1 << 0;
const CC_IOSQES: u32 = 6 << 16; // 2^6 = 64-byte submission entries
const CC_IOCQES: u32 = 4 << 20; // 2^4 = 16-byte completion entries
                                // CSS (6:4) = 000 NVM, MPS (10:7) = 0 -> 4 KiB, AMS (13:11) = 0 round robin: all zero.

// CSTS fields (§3.1.6).
const CSTS_RDY: u32 = 1 << 0;
const CSTS_CFS: u32 = 1 << 1;

// --- Commands (§4.2 SQE, §4.6 CQE) --------------------------------------------------------------
const SQE_BYTES: usize = 64;
const CQE_BYTES: usize = 16;

// Admin opcodes (§5, Figure "Opcodes for Admin Commands").
const ADM_CREATE_SQ: u8 = 0x01;
const ADM_CREATE_CQ: u8 = 0x05;
const ADM_IDENTIFY: u8 = 0x06;
// NVM opcodes (NVM Command Set spec §3, Figure "Opcodes for NVM Commands").
const NVM_FLUSH: u8 = 0x00;
const NVM_WRITE: u8 = 0x01;
const NVM_READ: u8 = 0x02;

// Identify CNS values (§5.15.1).
const CNS_NAMESPACE: u32 = 0x00;
const CNS_CONTROLLER: u32 = 0x01;

// Identify Controller offsets (§5.15.2.1).
const IDC_MN: usize = 24; // model number, 40 ASCII bytes
const IDC_MDTS: usize = 77;
const IDC_NN: usize = 516; // number of namespaces, u32
const IDC_VWC: usize = 525; // bit 0: volatile write cache present
                            // Identify Namespace offsets (NVM Command Set spec, Identify Namespace data structure).
const IDN_NSZE: usize = 0; // namespace size in LBAs, u64
const IDN_NLBAF: usize = 25; // zero-based number of LBA formats
const IDN_FLBAS: usize = 26; // bits 3:0 select the format in use
const IDN_LBAF: usize = 128; // LBA format table, 4 bytes each: MS u16, LBADS u8, RP u8

// Create I/O Completion Queue, CDW11 (§5.4): PC bit 0, IEN bit 1, interrupt vector 31:16.
const CQ_PC: u32 = 1 << 0;
const CQ_IEN: u32 = 1 << 1;
const CQ_IV_SHIFT: u32 = 16;

/// The one namespace this driver speaks to.
pub const NSID: u32 = 1;
/// Entries per queue this driver asks for (capped by CAP.MQES + 1).
pub const QUEUE_DEPTH_WANT: u16 = 16;
/// Blocks one command of a run carries at most; the controller's MDTS may lower it (ADR-291).
pub const NVME_RUN_BLOCKS: usize = 8;
/// Commands of a run behind one doorbell at most; the queue size may lower it (ADR-291).
pub const NVME_IN_FLIGHT: usize = 4;
/// Data frames of the run slots.
const RUN_FRAMES: usize = NVME_IN_FLIGHT * NVME_RUN_BLOCKS;
/// Largest MDTS exponent worth computing: past it the run cap above is what binds anyway.
const MDTS_SHIFT_CAP: u8 = 15;
/// DMA regions the driver holds: two queue pairs, the single-block frame, the run frames and one
/// frame of PRP lists.
const DMA_REGIONS: usize = 5 + RUN_FRAMES + 1;
/// Bytes of one PRP list entry (§4.3).
const PRP_ENTRY_BYTES: usize = 8;
// All slots' PRP lists share one frame.
const _: () = assert!(NVME_IN_FLIGHT * (NVME_RUN_BLOCKS - 1) * PRP_ENTRY_BYTES <= BLOCK_SIZE);
/// Time budget for one command's completion.
pub const COMMAND_BUDGET_NS: u64 = 20_000_000_000;
/// Upper bound on any ready-wait even if CAP.TO claims longer (TO max is 127.5 s).
const READY_CAP_NS: u64 = 60_000_000_000;

/// How the controller's register window (BAR0) is reached. MMIO on hardware; a simulation in tests.
pub trait NvmeRegs {
    fn r32(&self, off: usize) -> u32;
    fn w32(&self, off: usize, v: u32);
    fn r64(&self, off: usize) -> u64 {
        self.r32(off) as u64 | (self.r32(off + 4) as u64) << 32
    }
    fn w64(&self, off: usize, v: u64) {
        self.w32(off, v as u32);
        self.w32(off + 4, (v >> 32) as u32);
    }
}

/// BAR0 reached through an identity-mapped device-memory window.
pub struct MmioRegs {
    base: usize,
}

impl MmioRegs {
    /// # Safety
    /// `base` must be the mapped BAR0 of an NVMe controller, at least 0x2000 bytes long.
    pub unsafe fn new(base: usize) -> Self {
        MmioRegs { base }
    }
}

impl NvmeRegs for MmioRegs {
    fn r32(&self, off: usize) -> u32 {
        // SAFETY: `new` requires a mapped BAR0; offsets used are inside the first two pages.
        unsafe { read_volatile((self.base + off) as *const u32) }
    }
    fn w32(&self, off: usize, v: u32) {
        // SAFETY: as above.
        unsafe { write_volatile((self.base + off) as *mut u32, v) }
    }
}

/// Why a command did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NvmeError {
    /// No completion within the budget.
    Timeout,
    /// A completion named a command id this driver did not issue.
    WrongCommandId,
    /// A completion named a submission queue other than the one used.
    WrongQueue,
    /// A completion named a command of this run that had already been answered.
    DuplicateCompletion,
    /// Status Code Type / Status Code non-zero: (SCT << 8) | SC.
    Status(u16),
    /// A buffer about to be handed to the controller is not a registered DMA region.
    Unregistered,
    /// An earlier command timed out or was answered by a completion that was not its own, so the
    /// controller may still own a slot and a buffer this command would reuse: every command is
    /// refused, before the doorbell, until [`Nvme::reset`] (ADR-266).
    Wedged,
}

/// What init observed, for the caller's log line.
#[derive(Clone, Copy, Debug)]
pub struct NvmeReport {
    pub version: u32,
    pub queue_depth: u16,
    pub doorbell_stride: usize,
    pub namespaces: u32,
    pub lba_bytes: usize,
    pub namespace_lbas: u64,
    pub volatile_cache: bool,
    pub mdts: u8,
    /// Model number as reported (ASCII, space padded).
    pub model: [u8; 40],
}

/// One submission entry's variable fields.
#[derive(Clone, Copy, Default)]
struct Cmd {
    opcode: u8,
    nsid: u32,
    prp1: usize,
    prp2: usize,
    cdw: [u32; 3],
}

struct Queue {
    sq: usize,
    cq: usize,
    qid: u16,
    tail: Cell<u16>,
    head: Cell<u16>,
    phase: Cell<bool>,
}

/// A live NVMe controller with namespace 1 attached.
pub struct Nvme<H: VirtioHal, R: NvmeRegs> {
    regs: R,
    admin: Queue,
    io: Queue,
    data: usize,
    /// Run slot `j` owns frames `j * NVME_RUN_BLOCKS ..` and its own stretch of `prp_lists`.
    run: [usize; RUN_FRAMES],
    prp_lists: usize,
    /// Blocks per command of a run: [`NVME_RUN_BLOCKS`], or less if MDTS says so.
    run_blocks: usize,
    depth: u16,
    stride: usize,
    next_cid: Cell<u16>,
    lbas_per_block: u64,
    namespace_lbas: u64,
    volatile_cache: bool,
    /// Identify Controller's serial is exactly [`SCRATCH_SERIAL`]: the only controller written.
    scratch: bool,
    dma: DmaRegistry,
    budget_ns: u64,
    /// The MSI-X vector the I/O completion queue interrupts on, when it was created with
    /// interrupts enabled (ADR-264); `None` = a polled queue, which refuses a completion wait.
    io_vector: Option<u16>,
    /// How an I/O command waits for its completion: `None` spins, `Some(wait)` hands each look to
    /// the platform, which sleeps until the device's interrupt (ADR-264).
    wait: Option<CompletionWait>,
    /// I/O commands completed through the platform's wait, and by spinning.
    slept: Cell<u64>,
    polled: Cell<u64>,
    /// Diagnostic for the lost-wakeup proof: the NEXT wait's first look finds the completion
    /// already landed, then reports "not ready", exactly the window a completion races a wait.
    stale_look: Cell<bool>,
    /// A command was posted and never properly answered: the controller may still complete it
    /// late, into a slot and a data frame the next command would reuse (ADR-266).
    wedged: Cell<bool>,
    /// How long the controller may take to change CSTS.RDY (CAP.TO, capped), kept for `reset`.
    ready_ns: u64,
    _hal: PhantomData<H>,
}

/// The serial number that marks a controller this driver may write (ADR-228). A real machine's
/// SSD holds someone's data; nothing without this mark is ever written.
pub const SCRATCH_SERIAL: &[u8] = b"ALETHEIA-SCRATCH";
const IDC_SN: usize = 4; // serial number, 20 ASCII bytes, space padded

/// A disabled controller does no DMA: a driver nobody holds stops it (ADR-228).
impl<H: VirtioHal, R: NvmeRegs> Drop for Nvme<H, R> {
    fn drop(&mut self) {
        self.regs.w32(REG_CC, 0);
    }
}

fn wait_status<H: VirtioHal, R: NvmeRegs>(
    regs: &R,
    want_ready: bool,
    budget_ns: u64,
) -> Result<(), &'static str> {
    let started = H::now_ns();
    loop {
        let csts = regs.r32(REG_CSTS);
        if csts == 0xFFFF_FFFF {
            return Err("nvme: controller status reads all-ones (device gone) - fail closed");
        }
        if want_ready && csts & CSTS_CFS != 0 {
            return Err("nvme: controller reports fatal status while enabling");
        }
        if (csts & CSTS_RDY != 0) == want_ready {
            return Ok(());
        }
        if H::now_ns().wrapping_sub(started) > budget_ns {
            return Err("nvme: controller ready bit did not change within CAP.TO");
        }
        core::hint::spin_loop();
    }
}

/// Program the admin queue on a DISABLED controller and enable it (§3.5.1: AQA/ASQ/ACQ may only be
/// written while CC.EN = 0 and CSTS.RDY = 0). Vector 0, the admin queue's, stays masked (§3.1.3):
/// admin completions are polled, so only the I/O queue's own vector can ever interrupt (ADR-264).
fn enable_admin<H: VirtioHal, R: NvmeRegs>(
    regs: &R,
    asq: usize,
    acq: usize,
    depth: u16,
    ready_ns: u64,
) -> Result<(), &'static str> {
    let q = (depth - 1) as u32;
    regs.w32(REG_AQA, q << 16 | q);
    regs.w64(REG_ASQ, asq as u64);
    regs.w64(REG_ACQ, acq as u64);
    H::barrier();
    regs.w32(REG_CC, CC_EN | CC_IOSQES | CC_IOCQES);
    wait_status::<H, R>(regs, true, ready_ns)?;
    regs.w32(REG_INTMS, 1);
    Ok(())
}

unsafe fn rd8(a: usize) -> u8 {
    unsafe { read_volatile(a as *const u8) }
}
unsafe fn rd32(a: usize) -> u32 {
    unsafe { read_volatile(a as *const u32) }
}
unsafe fn rd64(a: usize) -> u64 {
    unsafe { read_volatile(a as *const u64) }
}

impl<H: VirtioHal, R: NvmeRegs> Nvme<H, R> {
    /// Reset, configure the admin queue, enable, identify, create one I/O queue pair.
    ///
    /// # Safety
    /// `regs` must reach a live NVMe controller's BAR0 and `H::alloc_frame` must return zeroed,
    /// identity-mapped frames this kernel owns exclusively (they become the controller's DMA targets).
    pub unsafe fn init(regs: R) -> Result<(Self, NvmeReport), &'static str> {
        unsafe { Self::init_with_io_vector(regs, None) }
    }

    /// [`Self::init`], creating the I/O completion queue with interrupts enabled on MSI-X vector
    /// `io_vector` when one is given (ADR-264). The admin queue stays polled and vector 0 stays
    /// masked at the controller, so an I/O interrupt is exactly one I/O completion.
    ///
    /// # Safety
    /// As [`Self::init`]. `io_vector`, when given, must name an MSI-X table entry the caller
    /// programs before the first I/O command waits on it.
    pub unsafe fn init_with_io_vector(
        regs: R,
        io_vector: Option<u16>,
    ) -> Result<(Self, NvmeReport), &'static str> {
        let cap = regs.r64(REG_CAP);
        if cap == u64::MAX {
            return Err("nvme: CAP reads all-ones (no controller behind BAR0)");
        }
        if cap & CAP_CSS_NVM == 0 {
            return Err("nvme: controller does not support the NVM command set - fail closed");
        }
        if (cap >> CAP_MPSMIN_SHIFT) & 0xF != 0 {
            return Err("nvme: controller minimum page size is above 4 KiB - fail closed");
        }
        let mqes = (cap & CAP_MQES_MASK) as u32 + 1;
        if mqes < 2 {
            return Err("nvme: CAP.MQES allows fewer than two queue entries");
        }
        let depth = core::cmp::min(QUEUE_DEPTH_WANT as u32, mqes) as u16;
        let stride = 4usize << ((cap >> CAP_DSTRD_SHIFT) & 0xF);
        let ready_ns = core::cmp::min(
            ((cap >> CAP_TO_SHIFT) & 0xFF).max(1) * 500_000_000,
            READY_CAP_NS,
        );
        let version = regs.r32(REG_VS);

        // Disable first (§3.5.1 "Controller Initialization"): admin queue registers may only be
        // written while CC.EN = 0 and CSTS.RDY = 0.
        if regs.r32(REG_CC) & CC_EN != 0 {
            regs.w32(REG_CC, 0);
        }
        wait_status::<H, R>(&regs, false, ready_ns)?;

        let mut frames = [0usize; 5];
        for f in frames.iter_mut() {
            *f = H::alloc_frame().ok_or("nvme: frame allocator exhausted")?;
        }
        let [asq, acq, iosq, iocq, data] = frames;
        let mut dma = DmaRegistry::new();
        for (addr, owner) in [
            (asq, "nvme.admin-sq"),
            (acq, "nvme.admin-cq"),
            (iosq, "nvme.io-sq"),
            (iocq, "nvme.io-cq"),
            (data, "nvme.data"),
        ] {
            dma.register(addr, crate::dma::PAGE, owner)
                .map_err(|_| "nvme: a queue or data frame was refused as a DMA region")?;
        }
        let mut run = [0usize; RUN_FRAMES];
        for f in run.iter_mut() {
            *f = H::alloc_frame().ok_or("nvme: frame allocator exhausted")?;
            dma.register(*f, crate::dma::PAGE, "nvme.run-data")
                .map_err(|_| "nvme: a run data frame was refused as a DMA region")?;
        }
        let prp_lists = H::alloc_frame().ok_or("nvme: frame allocator exhausted")?;
        dma.register(prp_lists, crate::dma::PAGE, "nvme.prp-lists")
            .map_err(|_| "nvme: the PRP list frame was refused as a DMA region")?;

        enable_admin::<H, R>(&regs, asq, acq, depth, ready_ns)?;

        let mut dev = Nvme {
            regs,
            admin: Queue {
                sq: asq,
                cq: acq,
                qid: 0,
                tail: Cell::new(0),
                head: Cell::new(0),
                phase: Cell::new(true),
            },
            io: Queue {
                sq: iosq,
                cq: iocq,
                qid: 1,
                tail: Cell::new(0),
                head: Cell::new(0),
                phase: Cell::new(true),
            },
            data,
            run,
            prp_lists,
            run_blocks: 1,
            depth,
            stride,
            next_cid: Cell::new(1),
            lbas_per_block: 0,
            namespace_lbas: 0,
            volatile_cache: false,
            scratch: false,
            dma,
            budget_ns: COMMAND_BUDGET_NS,
            io_vector,
            wait: None,
            slept: Cell::new(0),
            polled: Cell::new(0),
            stale_look: Cell::new(false),
            wedged: Cell::new(false),
            ready_ns,
            _hal: PhantomData,
        };

        // Identify Controller.
        dev.admin_cmd(ADM_IDENTIFY, 0, data, CNS_CONTROLLER, 0)
            .map_err(|_| "nvme: Identify Controller failed")?;
        let nn = rd32(data + IDC_NN);
        let vwc = rd8(data + IDC_VWC) & 1 != 0;
        let mdts = rd8(data + IDC_MDTS);
        let mut model = [0u8; 40];
        for (i, b) in model.iter_mut().enumerate() {
            *b = rd8(data + IDC_MN + i);
        }
        let mut sn = [0u8; 20];
        for (i, b) in sn.iter_mut().enumerate() {
            *b = rd8(data + IDC_SN + i);
        }
        let sn_end = sn
            .iter()
            .rposition(|&c| c != b' ' && c != 0)
            .map_or(0, |e| e + 1);
        dev.scratch = &sn[..sn_end] == SCRATCH_SERIAL;
        if nn < NSID {
            return Err("nvme: controller reports no namespace 1");
        }

        // Identify Namespace 1.
        dev.admin_cmd(ADM_IDENTIFY, NSID, data, CNS_NAMESPACE, 0)
            .map_err(|_| "nvme: Identify Namespace 1 failed")?;
        let nsze = rd64(data + IDN_NSZE);
        let nlbaf = rd8(data + IDN_NLBAF);
        let fmt = rd8(data + IDN_FLBAS) & 0xF;
        if fmt > nlbaf {
            return Err("nvme: FLBAS selects an LBA format beyond NLBAF - fail closed");
        }
        let lbaf = rd32(data + IDN_LBAF + 4 * fmt as usize);
        let ms = lbaf & 0xFFFF;
        let lbads = (lbaf >> 16) & 0xFF;
        if ms != 0 {
            return Err("nvme: namespace 1 carries per-LBA metadata - unsupported, fail closed");
        }
        if !(9..=12).contains(&lbads) {
            return Err("nvme: namespace 1 LBA size is not 512 B..4 KiB - fail closed");
        }
        let lba_bytes = 1usize << lbads;
        if nsze == 0 {
            return Err("nvme: namespace 1 is empty");
        }
        dev.lbas_per_block = (BLOCK_SIZE / lba_bytes) as u64;
        dev.namespace_lbas = nsze;
        dev.volatile_cache = vwc;
        // MDTS is in units of the minimum page size (4 KiB, checked above); 0 means no limit.
        dev.run_blocks = match mdts {
            0 => NVME_RUN_BLOCKS,
            n => NVME_RUN_BLOCKS.min(1usize << n.min(MDTS_SHIFT_CAP)),
        };

        dev.create_io_queues()?;

        let report = NvmeReport {
            version,
            queue_depth: depth,
            doorbell_stride: stride,
            namespaces: nn,
            lba_bytes,
            namespace_lbas: nsze,
            volatile_cache: vwc,
            mdts,
            model,
        };
        Ok((dev, report))
    }

    /// Create I/O Completion Queue 1 (§5.4): PC=1, and IEN=1 with its vector only when the caller
    /// armed one (polled otherwise). Then SQ 1 bound to CQ 1 (§5.5).
    fn create_io_queues(&self) -> Result<(), &'static str> {
        let qdw10 = ((self.depth - 1) as u32) << 16 | 1;
        let cq_flags = match self.io_vector {
            Some(iv) => CQ_PC | CQ_IEN | (iv as u32) << CQ_IV_SHIFT,
            None => CQ_PC,
        };
        self.admin_cmd(ADM_CREATE_CQ, 0, self.io.cq, qdw10, cq_flags)
            .map_err(|_| "nvme: Create I/O Completion Queue failed")?;
        self.admin_cmd(ADM_CREATE_SQ, 0, self.io.sq, qdw10, 1 << 16 | 1)
            .map_err(|_| "nvme: Create I/O Submission Queue failed")?;
        Ok(())
    }

    /// Bring a wedged (or healthy) controller back on the frames it already has (ADR-266):
    /// disable it, which deletes its I/O queues and ends any command it still held (§3.7.2), wait
    /// for CSTS.RDY = 0, zero both queue pairs and restart our indices, then enable and recreate
    /// the I/O pair with the same vector. Nothing is allocated, so a reset on a heap that never
    /// frees costs nothing; a reset that fails leaves the driver wedged.
    pub fn reset(&mut self) -> Result<(), &'static str> {
        self.wedged.set(true);
        self.regs.w32(REG_CC, 0);
        wait_status::<H, R>(&self.regs, false, self.ready_ns)?;
        for q in [&self.admin, &self.io] {
            // SAFETY: both frames of each queue are ours (registered, identity-mapped), and the
            // controller is disabled, so it no longer reads or writes them.
            unsafe {
                core::ptr::write_bytes(q.sq as *mut u8, 0, crate::dma::PAGE);
                core::ptr::write_bytes(q.cq as *mut u8, 0, crate::dma::PAGE);
            }
            q.tail.set(0);
            q.head.set(0);
            q.phase.set(true);
        }
        enable_admin::<H, R>(
            &self.regs,
            self.admin.sq,
            self.admin.cq,
            self.depth,
            self.ready_ns,
        )?;
        self.wedged.set(false);
        if let Err(e) = self.create_io_queues() {
            self.wedged.set(true);
            return Err(e);
        }
        Ok(())
    }

    /// Whether every command is refused until [`Self::reset`].
    pub fn is_wedged(&self) -> bool {
        self.wedged.get()
    }

    /// Tighten (or restore) the per-command completion budget.
    pub fn set_completion_budget_ns(&mut self, ns: u64) {
        self.budget_ns = ns;
    }

    /// Wait for I/O completions through `wait` (sleeping until the device's interrupt) instead of
    /// spinning, or spin again with `None` (ADR-264). Refuses by name a controller whose I/O queue
    /// was created without interrupts: a wait on an unarmed queue could only ever end on the clock.
    pub fn set_completion_wait(
        &mut self,
        wait: Option<CompletionWait>,
    ) -> Result<(), &'static str> {
        if wait.is_some() && self.io_vector.is_none() {
            return Err(
                "nvme: the I/O queue has no interrupt vector - a wait could never be woken",
            );
        }
        self.wait = wait;
        Ok(())
    }

    /// I/O commands completed through the platform's wait, and by spinning.
    pub fn completion_counts(&self) -> (u64, u64) {
        (self.slept.get(), self.polled.get())
    }

    /// The MSI-X vector the I/O queue interrupts on, if it was created with one.
    pub fn io_vector(&self) -> Option<u16> {
        self.io_vector
    }

    /// The grants this driver holds for its controller (queues + data), for the IOMMU window.
    pub fn dma_grants(&self) -> alloc::vec::Vec<crate::dma::Grant> {
        self.dma.grants()
    }

    /// Does the DMA gate refuse an address this driver never registered, with all five frames live?
    pub fn dma_gate_refuses_unregistered(&self) -> bool {
        !self.dma.visible(0x7fff_0000_0000, 64)
            && !self.dma.visible(self.data, crate::dma::PAGE * 2)
            && self.dma.live_regions() == DMA_REGIONS
    }

    /// Does this controller carry the scratch serial (the only kind this driver writes)?
    pub fn is_scratch(&self) -> bool {
        self.scratch
    }

    /// Bytes per logical block of namespace 1.
    pub fn lba_bytes(&self) -> usize {
        BLOCK_SIZE / self.lbas_per_block as usize
    }

    fn admin_cmd(
        &self,
        opcode: u8,
        nsid: u32,
        prp1: usize,
        cdw10: u32,
        cdw11: u32,
    ) -> Result<u32, NvmeError> {
        self.submit(&self.admin, opcode, nsid, prp1, [cdw10, cdw11, 0])
    }

    fn sq_doorbell(&self, qid: u16) -> usize {
        REG_DOORBELL_BASE + (2 * qid as usize) * self.stride
    }

    fn cq_doorbell(&self, qid: u16) -> usize {
        REG_DOORBELL_BASE + (2 * qid as usize + 1) * self.stride
    }

    /// One command: a batch of one.
    fn submit(
        &self,
        q: &Queue,
        opcode: u8,
        nsid: u32,
        prp1: usize,
        cdw: [u32; 3],
    ) -> Result<u32, NvmeError> {
        self.submit_batch(
            q,
            &[Cmd {
                opcode,
                nsid,
                prp1,
                prp2: 0,
                cdw,
            }],
        )
    }

    /// Blocks one command of a run carries.
    pub fn run_blocks(&self) -> usize {
        self.run_blocks
    }

    /// Commands of a run that may be in flight: a queue of `depth` entries holds `depth - 1`.
    pub fn in_flight(&self) -> usize {
        NVME_IN_FLIGHT.min(self.depth as usize - 1)
    }

    /// Write the SQEs, ring the tail doorbell ONCE, and reap one completion per command, matched by
    /// command id in any order. Returns DW0 of the last completion.
    ///
    /// Why no device DMA can land in reused memory: every address a command carries is one of the
    /// driver's own frames, which are never freed or lent, and callers get copies. An error status
    /// is remembered and the rest of the batch still reaped, so nothing is left with the controller.
    /// Every other failure (silence, a foreign or repeated id, a wrong queue) wedges the driver:
    /// commands may still be live, and nothing touches their frames again until [`Self::reset`] has
    /// disabled the controller, which ends them.
    fn submit_batch(&self, q: &Queue, cmds: &[Cmd]) -> Result<u32, NvmeError> {
        if self.wedged.get() {
            return Err(NvmeError::Wedged);
        }
        debug_assert!(cmds.len() <= self.in_flight().max(1));
        // THE GATE (REQ-DRV-006): every buffer address a command carries must lie in a registered
        // page. All are checked before any entry is written, so a refusal posts nothing.
        let page = !(crate::dma::PAGE - 1);
        for c in cmds {
            for prp in [c.prp1, c.prp2] {
                if prp != 0 && !self.dma.visible(prp & page, crate::dma::PAGE) {
                    return Err(NvmeError::Unregistered);
                }
            }
        }
        let mut cids = [0u16; NVME_IN_FLIGHT];
        let mut tail = q.tail.get();
        for (c, slot) in cmds.iter().zip(cids.iter_mut()) {
            let cid = self.next_cid.get();
            // CID 0 is skipped so a zeroed completion slot can never match a live command.
            self.next_cid.set(if cid == u16::MAX { 1 } else { cid + 1 });
            *slot = cid;
            let sqe = q.sq + tail as usize * SQE_BYTES;
            // SAFETY: `sqe` lies inside the queue's registered, identity-mapped frame
            // (depth*64 <= 4096).
            unsafe {
                let w = sqe as *mut u32;
                for i in 0..16 {
                    write_volatile(w.add(i), 0);
                }
                // CDW0: opcode 7:0, FUSE 9:8 = 0, PSDT 15:14 = 0 (PRPs), CID 31:16.
                write_volatile(w, c.opcode as u32 | (cid as u32) << 16);
                write_volatile(w.add(1), c.nsid);
                write_volatile((sqe + 24) as *mut u64, c.prp1 as u64); // PRP1 = DW6..7
                write_volatile((sqe + 32) as *mut u64, c.prp2 as u64); // PRP2 = DW8..9
                write_volatile(w.add(10), c.cdw[0]);
                write_volatile(w.add(11), c.cdw[1]);
                write_volatile(w.add(12), c.cdw[2]);
            }
            tail = (tail + 1) % self.depth;
        }
        q.tail.set(tail);
        H::barrier();
        self.regs.w32(self.sq_doorbell(q.qid), tail as u32);

        // One clock budget for the whole batch (ADR-150).
        let started = H::now_ns();
        let mut answered = [false; NVME_IN_FLIGHT];
        let mut refused = None;
        let mut last = 0;
        for _ in cmds {
            let (dw0, dw2, dw3) = self.reap(q, started)?;
            let id = (dw3 & 0xFFFF) as u16;
            // A completion that is nobody's means a command of ours is still outstanding.
            let fault = match cids[..cmds.len()].iter().position(|&c| c == id) {
                None => Some(NvmeError::WrongCommandId),
                Some(j) if answered[j] => Some(NvmeError::DuplicateCompletion),
                Some(_) if dw2 >> 16 != q.qid as u32 => Some(NvmeError::WrongQueue),
                Some(j) => {
                    answered[j] = true;
                    None
                }
            };
            if let Some(e) = fault {
                self.wedged.set(true);
                return Err(e);
            }
            // Status field 31:17: SC 24:17, SCT 27:25 (§4.6.1).
            let sc = (dw3 >> 17) & 0xFF;
            let sct = (dw3 >> 25) & 0x7;
            if (sc != 0 || sct != 0) && refused.is_none() {
                refused = Some(NvmeError::Status((sct << 8 | sc) as u16));
            }
            last = dw0;
        }
        refused.map_or(Ok(last), Err)
    }

    /// Wait for the CQ slot at head to flip its phase, consume it, and return its DW0, DW2, DW3.
    fn reap(&self, q: &Queue, started: u64) -> Result<(u32, u32, u32), NvmeError> {
        let head = q.head.get();
        let cqe = q.cq + head as usize * CQE_BYTES;
        // The phase bit of the slot at head says whether the controller has posted into it.
        // SAFETY (closure): `cqe` lies inside the completion queue's registered frame.
        let posted = || {
            let dw3 = unsafe { read_volatile((cqe + 12) as *const u32) };
            ((dw3 >> 16) & 1 != 0) == q.phase.get()
        };
        // Only the I/O queue has an interrupt; admin commands are polled.
        let wait = if q.qid != 0 { self.wait } else { None };
        // Whether this command really entered the platform's wait: that call, not the
        // configuration, is what credits it as "completed through the wait" (`slept`). A wait is
        // entered once BEFORE the first look: its own check (interrupts off) finds a completion that
        // is already there and returns without sleeping, so an early completion is still proved to
        // have gone through the platform and a driver that spins instead cannot be credited.
        let mut entered = false;
        let dw3 = loop {
            if let Some(wait) = wait {
                entered = true;
                wait(&|| {
                    if self.stale_look.replace(false) {
                        // The lost-wakeup window: the completion lands (and its interrupt
                        // latches) between the wait's check and its sleep. Let it land, then
                        // report the stale "not ready" the check would have seen.
                        while !posted() && H::now_ns().wrapping_sub(started) <= self.budget_ns {
                            core::hint::spin_loop();
                        }
                        return false;
                    }
                    posted()
                });
            }
            if posted() {
                // SAFETY: as above.
                break unsafe { read_volatile((cqe + 12) as *const u32) };
            }
            if H::now_ns().wrapping_sub(started) > self.budget_ns {
                // A command is still the controller's: it may complete late into this slot and
                // its data frame, where the next command would take its answer for its own.
                self.wedged.set(true);
                return Err(NvmeError::Timeout);
            }
            if wait.is_none() {
                core::hint::spin_loop();
            }
        };
        H::barrier();
        let (dw0, dw2) = unsafe {
            (
                read_volatile(cqe as *const u32),
                read_volatile((cqe + 8) as *const u32),
            )
        };
        // Consume the slot whatever it says, so the queue stays in step with the controller.
        let new_head = (head + 1) % self.depth;
        if new_head == 0 {
            q.phase.set(!q.phase.get());
        }
        q.head.set(new_head);
        // The CQ head doorbell is the acknowledgement: it frees the slot and lets the controller
        // drop its pending interrupt (§4.1.3).
        self.regs.w32(self.cq_doorbell(q.qid), new_head as u32);
        if q.qid != 0 {
            let counter = if entered { &self.slept } else { &self.polled };
            counter.set(counter.get() + 1);
        }

        Ok((dw0, dw2, dw3))
    }

    fn io(&self, opcode: u8, idx: usize) -> Result<(), StorageError> {
        let slba = idx as u64 * self.lbas_per_block;
        let nlb = (self.lbas_per_block - 1) as u32; // zero-based
        self.submit(
            &self.io,
            opcode,
            NSID,
            self.data,
            [slba as u32, (slba >> 32) as u32, nlb],
        )
        .map(|_| ())
        .map_err(|_| StorageError::Device)
    }

    /// One command of `opcode` over `m` blocks from `idx` through run slot `j`, each frame first
    /// filled by `fill`: PRP1 is its first frame; PRP2 is 0 for one page, the second frame for
    /// two, else the slot's PRP list of frames 2..m (§4.3).
    fn run_cmd(
        &self,
        opcode: u8,
        j: usize,
        idx: usize,
        m: usize,
        fill: impl Fn(usize, &mut [u8]),
    ) -> Result<Cmd, StorageError> {
        let frames = &self.run[j * NVME_RUN_BLOCKS..][..m];
        for (k, &f) in frames.iter().enumerate() {
            if !self.dma.visible(f, BLOCK_SIZE) {
                return Err(StorageError::Device);
            }
            // SAFETY: the frame is ours, identity-mapped, and no command is in flight.
            fill(k, unsafe {
                core::slice::from_raw_parts_mut(f as *mut u8, BLOCK_SIZE)
            });
        }
        let prp2 = match m {
            1 => 0,
            2 => frames[1],
            _ => {
                let list = self.prp_lists + j * (NVME_RUN_BLOCKS - 1) * PRP_ENTRY_BYTES;
                for (k, &f) in frames[1..].iter().enumerate() {
                    // SAFETY: the entry is inside the registered PRP list frame (see the const
                    // assertion on its size), qword aligned, and no command is in flight.
                    unsafe { write_volatile((list as *mut u64).add(k), f as u64) };
                }
                list
            }
        };
        let slba = idx as u64 * self.lbas_per_block;
        let nlb = (m as u64 * self.lbas_per_block - 1) as u32; // zero-based
        Ok(Cmd {
            opcode,
            nsid: NSID,
            prp1: frames[0],
            prp2,
            cdw: [slba as u32, (slba >> 32) as u32, nlb],
        })
    }

    /// Read `out` from block `start`, `depth` commands behind each doorbell (ADR-291). A batch's
    /// bytes reach `out` only once every command of it has succeeded.
    fn read_runs(&self, start: usize, out: &mut [u8], depth: usize) -> Result<(), StorageError> {
        if !out.len().is_multiple_of(BLOCK_SIZE) {
            return Err(StorageError::BadBlockSize);
        }
        if start
            .checked_add(out.len() / BLOCK_SIZE)
            .is_none_or(|end| end > self.num_blocks())
        {
            return Err(StorageError::OutOfRange);
        }
        // Before any frame is written: a wedged driver's frames may still be the controller's.
        if self.wedged.get() {
            return Err(StorageError::Device);
        }
        let per = self.run_blocks;
        let depth = depth.clamp(1, self.in_flight());
        for (c, batch) in out.chunks_mut(depth * per * BLOCK_SIZE).enumerate() {
            let first = start + c * depth * per;
            let mut cmds = [Cmd::default(); NVME_IN_FLIGHT];
            let mut n = 0;
            for (j, run) in batch.chunks(per * BLOCK_SIZE).enumerate() {
                let m = run.len() / BLOCK_SIZE;
                // The same sentinel as a single read.
                cmds[j] = self.run_cmd(NVM_READ, j, first + j * per, m, |_, f| f.fill(0xA5))?;
                n += 1;
            }
            self.submit_batch(&self.io, &cmds[..n])
                .map_err(|_| StorageError::Device)?;
            for (b, blk) in batch.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
                let frame = self.run[(b / per) * NVME_RUN_BLOCKS + b % per];
                // SAFETY: our identity-mapped frame, and its command has completed.
                blk.copy_from_slice(unsafe {
                    core::slice::from_raw_parts(frame as *const u8, BLOCK_SIZE)
                });
            }
        }
        Ok(())
    }

    /// Write `blocks` from block `start`, `depth` commands behind each doorbell (ADR-296). Every
    /// command of a batch is answered before the next batch is posted, so a following flush covers
    /// them all. On an error nothing further is posted; which blocks landed is unknown.
    fn write_runs(
        &self,
        start: usize,
        blocks: &[&[u8; BLOCK_SIZE]],
        depth: usize,
    ) -> Result<(), StorageError> {
        if !self.scratch {
            return Err(StorageError::Device);
        }
        if start
            .checked_add(blocks.len())
            .is_none_or(|end| end > self.num_blocks())
        {
            return Err(StorageError::OutOfRange);
        }
        // Before any frame is written: a wedged driver's frames may still be the controller's.
        if self.wedged.get() {
            return Err(StorageError::Device);
        }
        let per = self.run_blocks;
        let depth = depth.clamp(1, self.in_flight());
        for (c, batch) in blocks.chunks(depth * per).enumerate() {
            let first = start + c * depth * per;
            let mut cmds = [Cmd::default(); NVME_IN_FLIGHT];
            let mut n = 0;
            for (j, run) in batch.chunks(per).enumerate() {
                cmds[j] = self.run_cmd(NVM_WRITE, j, first + j * per, run.len(), |k, f| {
                    f.copy_from_slice(run[k])
                })?;
                n += 1;
            }
            self.submit_batch(&self.io, &cmds[..n])
                .map_err(|_| StorageError::Device)?;
        }
        Ok(())
    }

    /// As [`Self::time_reads`] for writes (ADR-296). Writes back what the blocks already hold, so
    /// it changes nothing; `None` on a controller this driver may not write.
    pub fn time_writes(&mut self, start: usize, buf: &mut [u8]) -> Option<(u64, u64, u64)> {
        self.read_runs(start, buf, NVME_IN_FLIGHT).ok()?;
        let blocks: alloc::vec::Vec<&[u8; BLOCK_SIZE]> =
            buf.as_chunks::<BLOCK_SIZE>().0.iter().collect();
        let t0 = H::now_ns();
        for (i, blk) in blocks.iter().enumerate() {
            self.write_block(start + i, &blk[..]).ok()?;
        }
        let t1 = H::now_ns();
        self.write_runs(start, &blocks, 1).ok()?;
        let t2 = H::now_ns();
        self.write_runs(start, &blocks, NVME_IN_FLIGHT).ok()?;
        let t3 = H::now_ns();
        Some((
            t1.wrapping_sub(t0),
            t2.wrapping_sub(t1),
            t3.wrapping_sub(t2),
        ))
    }

    /// Time `out.len() / BLOCK_SIZE` blocks from `start` one command per block, then in runs one
    /// command at a time, then in runs with [`Self::in_flight`] behind each doorbell, in
    /// nanoseconds. Reported, never gated.
    pub fn time_reads(&self, start: usize, out: &mut [u8]) -> Option<(u64, u64, u64)> {
        let t0 = H::now_ns();
        for (i, blk) in out.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
            self.read_block(start + i, blk).ok()?;
        }
        let t1 = H::now_ns();
        self.read_runs(start, out, 1).ok()?;
        let t2 = H::now_ns();
        self.read_runs(start, out, NVME_IN_FLIGHT).ok()?;
        let t3 = H::now_ns();
        Some((
            t1.wrapping_sub(t0),
            t2.wrapping_sub(t1),
            t3.wrapping_sub(t2),
        ))
    }

    fn check(&self, idx: usize, len: usize) -> Result<(), StorageError> {
        if len != BLOCK_SIZE {
            return Err(StorageError::BadBlockSize);
        }
        if idx >= self.num_blocks() {
            return Err(StorageError::OutOfRange);
        }
        Ok(())
    }
}

impl<H: VirtioHal, R: NvmeRegs> BlockDevice for Nvme<H, R> {
    fn num_blocks(&self) -> usize {
        (self.namespace_lbas / self.lbas_per_block) as usize
    }

    fn read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        self.check(idx, buf.len())?;
        // Sentinel so a controller that completes without moving data is caught by the caller's
        // content checks rather than handing back the previous block.
        // SAFETY: the data frame is ours, identity-mapped, one command in flight.
        unsafe { core::ptr::write_bytes(self.data as *mut u8, 0xA5, BLOCK_SIZE) };
        self.io(NVM_READ, idx)?;
        let src = unsafe { core::slice::from_raw_parts(self.data as *const u8, BLOCK_SIZE) };
        buf.copy_from_slice(src);
        Ok(())
    }

    fn read_run(&self, start: usize, out: &mut [u8]) -> Result<(), StorageError> {
        self.read_runs(start, out, NVME_IN_FLIGHT)
    }

    fn write_block(&mut self, idx: usize, buf: &[u8]) -> Result<(), StorageError> {
        if !self.scratch {
            return Err(StorageError::Device); // never write a controller not marked scratch
        }
        self.check(idx, buf.len())?;
        // SAFETY: as above.
        let dst = unsafe { core::slice::from_raw_parts_mut(self.data as *mut u8, BLOCK_SIZE) };
        dst.copy_from_slice(buf);
        self.io(NVM_WRITE, idx)
    }

    fn write_run(
        &mut self,
        start: usize,
        blocks: &[&[u8; BLOCK_SIZE]],
    ) -> Result<(), StorageError> {
        self.write_runs(start, blocks, NVME_IN_FLIGHT)
    }

    fn flush(&mut self) -> Result<(), StorageError> {
        if !self.scratch {
            return Err(StorageError::Device);
        }
        if !self.volatile_cache {
            // No volatile write cache: a completed write is already non-volatile (§5.15.2.1 VWC).
            return Ok(());
        }
        self.submit(&self.io, NVM_FLUSH, NSID, 0, [0; 3])
            .map(|_| ())
            .map_err(|_| StorageError::Device)
    }
}

/// Blocks of the run invariants and of the boot's read timing.
pub const RUN_PROOF_BLOCKS: usize = 48;

/// The invariant suite for a real NVMe namespace. `expect_blocks` is the geometry the VM gate
/// attached. Its write group (which reformats) runs ONLY on a scratch controller. Returns invariants proved.
pub fn device_suite<H: VirtioHal, R: NvmeRegs, F: FnMut(usize, bool, &str)>(
    dev: &mut Nvme<H, R>,
    expect_blocks: usize,
    log: &mut F,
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
    check!(
        "nvme: controller enabled, namespace 1 identified, I/O queue pair created",
        dev.num_blocks() > 0
    );
    check!(
        "nvme: the DMA gate denies an unregistered buffer address (queues and data registered)",
        dev.dma_gate_refuses_unregistered()
    );
    let refused = dev.submit(&dev.io, NVM_READ, NSID, 0x7fff_0000_0000, [0; 3])
        == Err(NvmeError::Unregistered);
    check!(
        "nvme: a command carrying an unregistered PRP is refused before the doorbell",
        refused
    );
    let last = dev.num_blocks() - 1;
    let mut over = [0u8; BLOCK_SIZE];
    check!(
        "nvme: a block past the namespace end is refused without touching the device",
        dev.read_block(last + 1, &mut over) == Err(StorageError::OutOfRange)
    );
    // More commands than queue entries, READS only so any disk can carry it: the tail, head and
    // phase must wrap in step and every read return the same bytes.
    let mut first = [0u8; BLOCK_SIZE];
    let mut wrapped = dev.read_block(0, &mut first).is_ok();
    for _ in 0..(3 * dev.depth as usize) {
        let mut back = [0u8; BLOCK_SIZE];
        wrapped &= dev.read_block(0, &mut back).is_ok() && back == first;
    }
    check!(
        "nvme: queue tail, head and phase wrap in step over three full queue lengths",
        wrapped
    );
    // ADR-266: a wedged driver refuses before the doorbell and a reset brings it back. The wedge is
    // set directly: provoking a real timeout here would race the controller (one that completes
    // during the doorbell write never misses a look), and the hosted tests prove that a command
    // left with the device sets it. Two DIFFERENT blocks are read back after the reset, so a
    // controller that answered with a stale block could not pass.
    let mut second = [0u8; BLOCK_SIZE];
    let mut ok = dev.read_block(1, &mut second).is_ok();
    dev.wedged.set(true);
    let tail = dev.io.tail.get();
    let nlb = (dev.lbas_per_block - 1) as u32;
    ok &= dev.submit(&dev.io, NVM_READ, NSID, dev.data, [1, 0, nlb]) == Err(NvmeError::Wedged)
        && dev.io.tail.get() == tail;
    ok &= dev.reset().is_ok() && !dev.is_wedged();
    let mut b = [0u8; BLOCK_SIZE];
    ok &= dev.read_block(1, &mut b).is_ok() && b == second;
    ok &= dev.read_block(0, &mut b).is_ok() && b == first && dev.dma.live_regions() == DMA_REGIONS;
    check!(
        "nvme: a wedged driver refuses the next command before the doorbell, and a reset on the same frames brings it back reading the right blocks",
        ok
    );
    // Everything below WRITES. Only a controller marked scratch carries it (ADR-228); on any other
    // machine the read-only group above is the whole suite, and each VM gate pins which count.
    if !dev.is_scratch() {
        return Ok(n);
    }
    check!(
        "nvme: namespace capacity matches the attached image geometry",
        dev.num_blocks() == expect_blocks
    );
    let mut ok = true;
    for (i, blk) in [crate::storage::DATA_START + 5, last]
        .into_iter()
        .enumerate()
    {
        let pattern: [u8; BLOCK_SIZE] =
            core::array::from_fn(|j| (j as u8) ^ (0x5a + i as u8) ^ (blk as u8));
        let mut back = [0u8; BLOCK_SIZE];
        ok &= dev.write_block(blk, &pattern).is_ok()
            && dev.flush().is_ok()
            && dev.read_block(blk, &mut back).is_ok()
            && back == pattern;
    }
    check!(
        "nvme: write -> flush -> read-back round-trip (inner and LAST block) returns the bytes",
        ok
    );
    // Runs (ADR-291) over blocks that all differ, so a swapped or misbuilt PRP cannot pass: one,
    // two and many page commands, short and full batches, and more commands than the queue holds.
    let base = crate::storage::DATA_START + 20;
    let fill = |b: usize, blk: &mut [u8]| {
        for (j, x) in blk.iter_mut().enumerate() {
            *x = (b * 53 + j * 7 + j / 256 + 11) as u8;
        }
    };
    let mut block = [0u8; BLOCK_SIZE];
    let mut ok = true;
    for i in 0..RUN_PROOF_BLOCKS {
        fill(i, &mut block);
        ok &= dev.write_block(base + i, &block).is_ok();
    }
    let mut run = alloc::vec![0u8; RUN_PROOF_BLOCKS * BLOCK_SIZE];
    for len in [1, 2, 3, 7, 8, 9, 17, 33, 47, RUN_PROOF_BLOCKS] {
        let out = &mut run[..len * BLOCK_SIZE];
        out.fill(0);
        ok &= dev.read_run(base, out).is_ok();
        for (i, got) in out.as_chunks::<BLOCK_SIZE>().0.iter().enumerate() {
            fill(i, &mut block);
            ok &= *got == block;
        }
    }
    ok &= dev.read_run(last, &mut run[..2 * BLOCK_SIZE]) == Err(StorageError::OutOfRange);
    // Written as one run too (ADR-296): new bytes, read back one block at a time.
    for (i, blk) in run.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
        fill(i + RUN_PROOF_BLOCKS, blk);
    }
    let blocks: alloc::vec::Vec<&[u8; BLOCK_SIZE]> =
        run.as_chunks::<BLOCK_SIZE>().0.iter().collect();
    ok &= dev.write_run(base, &blocks).is_ok() && dev.flush().is_ok();
    for (i, want) in blocks.iter().enumerate() {
        let mut got = [0u8; BLOCK_SIZE];
        ok &= dev.read_block(base + i, &mut got).is_ok() && got == **want;
    }
    ok &= dev.write_run(last, &blocks[..2]) == Err(StorageError::OutOfRange);
    drop(blocks);
    drop(run);
    check!(
        "nvme: runs of commands in flight behind one doorbell write and read every block's own bytes, and a run off the namespace is refused",
        ok
    );
    let h1 = crate::storage::DATA_START + 10;
    let h2 = crate::storage::DATA_START + 11;
    let (a, b) = ([0xA1u8; BLOCK_SIZE], [0xB2u8; BLOCK_SIZE]);
    let committed = Journal::new()
        .commit(&mut *dev, &[(h1, a), (h2, b)])
        .is_ok();
    let mut recovered = Journal::new();
    let replayed = recovered.recover(&mut *dev) == Ok(true);
    check!(
        "nvme: journal commit + fresh recover reproduce state over the namespace",
        committed
            && replayed
            && recovered.read(&*dev, h1) == Ok(a)
            && recovered.read(&*dev, h2) == Ok(b)
    );
    let fs_base = n;
    match crate::fs::selftest_on(&mut *dev, |i, passed, name| log(fs_base + i, passed, name)) {
        Ok(count) => n += count,
        Err((i, name)) => return Err((fs_base + i, name)),
    }
    Ok(n)
}

impl<H: VirtioHal, R: NvmeRegs> Nvme<H, R> {
    /// Read a block with a deliberately stale first look at the completion queue: the wait's
    /// check finds the completion already landed (its interrupt latched) and still reports "not
    /// ready", so the sleep begins with the wake already pending. A wait that loses that wake
    /// sleeps to the clock's bound instead (ADR-264).
    pub fn race_read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        self.stale_look.set(true);
        let r = self.read_block(idx, buf);
        self.stale_look.set(false);
        r
    }

    /// Whether I/O completions go through a platform wait.
    pub fn waits_on_platform(&self) -> bool {
        self.wait.is_some()
    }
}

/// The interrupt group (ADR-264): proves the I/O queue's completions wake the CPU. READS only, so
/// it holds on any controller (scratch or not). `first` is the number of invariants already
/// proved, so the log keeps one numbering; the return is how many this group proved. `probe`
/// reads the platform's interrupt counters (and takes any interrupt already pending first).
///
/// Every check would FAIL if the path were reverted: a driver that spins is caught by its own
/// polled count, an unarmed vector by zero interrupts, an unacknowledged queue by extra ones, and a
/// lost wakeup by a sleep the bounding timer had to end.
pub fn interrupt_suite<H: VirtioHal, R: NvmeRegs, F: FnMut(usize, bool, &str)>(
    dev: &Nvme<H, R>,
    first: usize,
    probe: IrqProbe,
    log: &mut F,
) -> Result<usize, (usize, &'static str)> {
    let mut n = first;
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
    // A named fault is logged by its own name, so a failing boot says which property broke.
    macro_rules! verdict {
        ($name:expr, $res:expr, $pass:expr) => {{
            n += 1;
            let res: Result<(), crate::devirq::RunFault> = $res;
            let ok = res.map_or_else(|f| $pass(f), |_| true);
            match res {
                Err(f) if !ok => {
                    log(n, false, f.name());
                    return Err((n, f.name()));
                }
                _ => log(n, true, $name),
            }
        }};
    }
    check!(
        "nvme: the I/O queue was created with an interrupt vector and its commands wait through the platform",
        dev.io_vector().is_some() && dev.waits_on_platform()
    );
    // A run of three queue lengths plus one: the CQ phase flips and the ring wraps while every
    // completion arrives by interrupt.
    let mut base = [0u8; BLOCK_SIZE];
    check!(
        "nvme: a first interrupt-driven read completes",
        dev.read_block(0, &mut base).is_ok()
    );
    let commands = 3 * dev.depth as u64 + 1;
    let (slept0, polled0) = dev.completion_counts();
    let before = probe();
    let mut same = true;
    let mut completed = 0u64;
    for _ in 0..commands {
        let mut back = [0u8; BLOCK_SIZE];
        let ok = dev.read_block(0, &mut back).is_ok();
        completed += ok as u64;
        same &= ok && back == base;
    }
    let after = probe();
    let (slept1, polled1) = dev.completion_counts();
    let run = judge_run(commands, slept1 - slept0, polled1 - polled0, before, after);
    use crate::devirq::RunFault::{ExtraInterrupts, LostInterrupt, NoInterrupt, SilentlyPolled};
    verdict!(
        "nvme: every command of the run raised exactly one interrupt and none was polled (counted interrupts == completed commands)",
        run,
        |f| !matches!(f, SilentlyPolled | NoInterrupt | LostInterrupt | ExtraInterrupts)
    );
    check!(
        "nvme: the run's data is intact over a wrapped queue and a flipped phase",
        same
    );
    verdict!(
        "nvme: the CPU slept until the device answered, and no sleep needed the bounding timer",
        run,
        |_f| false
    );
    // The lost-wakeup window: the completion lands between the wait's check and its sleep.
    let (slept0, polled0) = dev.completion_counts();
    let before = probe();
    let mut raced = [0u8; BLOCK_SIZE];
    let landed = dev.race_read_block(0, &mut raced).is_ok() && raced == base;
    let after = probe();
    let (slept1, polled1) = dev.completion_counts();
    check!(
        "nvme: a completion that races the wait is not lost (its interrupt wakes the sleep at once, not the bounding timer)",
        landed && judge_run(1, slept1 - slept0, polled1 - polled0, before, after).is_ok()
    );
    // Acknowledged: a controller never posts into a full completion queue (tail + 1 == head, NVMe
    // §4.1.1), and the CQ head doorbell is the only way it learns a slot is free. The run above is
    // three queue lengths plus one, so it can only complete in full if the doorbell was written for
    // every slot: a skipped one stalls the ring at its depth and the command times out. (Message
    // interrupts are edges, one per entry, so a quiet window after the run proves nothing about the
    // doorbell; the ring running past its own depth does.)
    check!(
        "nvme: every completion of a run longer than the queue was consumed, so every completion queue head doorbell reached the controller",
        commands > dev.depth as u64 && completed == commands
    );
    // Several in flight (ADR-291): one interrupt may cover many completions, so the count is not
    // judged one to one; every completion still went through the wait and none needed the timer.
    // Last, so an interrupt still pending from the batch cannot reach an exact count above.
    let blocks = RUN_PROOF_BLOCKS.min(dev.num_blocks());
    let mut run = alloc::vec![0u8; blocks * BLOCK_SIZE];
    let (slept0, polled0) = dev.completion_counts();
    let before = probe();
    let mut ok = dev.read_run(0, &mut run).is_ok();
    let after = probe();
    let (slept1, polled1) = dev.completion_counts();
    for (i, got) in run.as_chunks::<BLOCK_SIZE>().0.iter().enumerate() {
        let mut one = [0u8; BLOCK_SIZE];
        ok &= dev.read_block(i, &mut one).is_ok() && *got == one;
    }
    check!(
        "nvme: a run of commands in flight completes through the wait by interrupt, with no bound wake",
        ok && slept1 - slept0 == blocks.div_ceil(dev.run_blocks) as u64
            && polled1 == polled0
            && after.interrupts > before.interrupts
            && after.bound_wakes == before.bound_wakes
    );
    Ok(n - first)
}

/// The fallback group (ADR-264): a controller whose completions cannot wake the CPU (no MSI-X
/// capability, an xAPIC in x2APIC mode, no GICv2m frame) runs polled, and says why. Passes only
/// when `reason` is not empty, the I/O queue was created without an interrupt vector, a read
/// completes, and every I/O command so far was polled with no wait armed: a machine that falls
/// back silently, or claims a reason while waiting on a wake that cannot come, fails here.
/// Returns the invariants proved (1).
pub fn fallback_suite<H: VirtioHal, R: NvmeRegs, F: FnMut(usize, bool, &str)>(
    dev: &Nvme<H, R>,
    first: usize,
    reason: &str,
    log: &mut F,
) -> Result<usize, (usize, &'static str)> {
    const NAME: &str =
        "nvme: completions are polled for a named, counted reason (no interrupt path armed)";
    let mut buf = [0u8; BLOCK_SIZE];
    let reads = dev.read_block(0, &mut buf).is_ok();
    let (slept, polled) = dev.completion_counts();
    let ok = !reason.is_empty()
        && reads
        && dev.io_vector().is_none()
        && !dev.waits_on_platform()
        && slept == 0
        && polled > 0;
    log(first + 1, ok, NAME);
    if ok {
        Ok(1)
    } else {
        Err((
            first + 1,
            "nvme: fallback to polling without a named reason or with a wait armed",
        ))
    }
}

/// Time [`RUN_PROOF_BLOCKS`] blocks three ways and format the boot's line (ADR-291).
pub fn log_read_times<H: VirtioHal, R: NvmeRegs>(
    dev: &Nvme<H, R>,
    start: usize,
    out: &mut dyn FnMut(&str),
) {
    let mut buf = alloc::vec![0u8; RUN_PROOF_BLOCKS * BLOCK_SIZE];
    if let Some((one, run, deep)) = dev.time_reads(start, &mut buf) {
        out(&alloc::format!(
            "[nvme] {} blocks: {} us one command per block, {} us in runs of {}, {} us {} runs in flight ({}x)",
            RUN_PROOF_BLOCKS,
            one / 1000,
            run / 1000,
            dev.run_blocks(),
            deep / 1000,
            dev.in_flight(),
            one / deep.max(1)
        ));
    }
}

/// Time [`RUN_PROOF_BLOCKS`] blocks written three ways and format the boot's line (ADR-296).
pub fn log_write_times<H: VirtioHal, R: NvmeRegs>(
    dev: &mut Nvme<H, R>,
    start: usize,
    out: &mut dyn FnMut(&str),
) {
    let mut buf = alloc::vec![0u8; RUN_PROOF_BLOCKS * BLOCK_SIZE];
    if let Some((one, run, deep)) = dev.time_writes(start, &mut buf) {
        out(&alloc::format!(
            "[nvme] {} blocks written: {} us one command per block, {} us in runs of {}, {} us {} runs in flight ({}x)",
            RUN_PROOF_BLOCKS,
            one / 1000,
            run / 1000,
            dev.run_blocks(),
            deep / 1000,
            dev.in_flight(),
            one / deep.max(1)
        ));
    }
}

/// Format the init report as the one boot log line every target prints.
pub fn log_report(r: &NvmeReport, bus: u8, dev: u8, func: u8, out: &mut dyn FnMut(&str)) {
    use core::fmt::Write;
    let model = core::str::from_utf8(&r.model).unwrap_or("?").trim_end();
    let mut s = alloc::string::String::new();
    let _ = write!(
        s,
        "[nvme] controller @ PCI {:02x}:{:02x}.{} v{}.{} \"{}\" depth {} stride {} ns {} lba {} B x {} vwc {}",
        bus,
        dev,
        func,
        r.version >> 16,
        (r.version >> 8) & 0xFF,
        model,
        r.queue_depth,
        r.doorbell_stride,
        r.namespaces,
        r.lba_bytes,
        r.namespace_lbas,
        r.volatile_cache
    );
    out(&s);
}
