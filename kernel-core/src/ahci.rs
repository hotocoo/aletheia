//! AHCI (SATA) driver (REQ-DRV-011, ADR-225): the disk controller class almost every PC and every
//! mainstream hypervisor ships. One command slot per port, one PRD entry, polled, DMA-gated.
//! A run of blocks goes as several READ FPDMA QUEUED commands in flight where the HBA and the
//! disk both have NCQ (ADR-297), and is written the same way by WRITE FPDMA QUEUED (ADR-302).
//!
//! Register offsets and structures are from the Serial ATA AHCI 1.3.1 specification (section
//! named per constant) and were checked against QEMU's `hw/ide/ahci-internal.h`; ATA commands
//! and IDENTIFY words are from ATA/ATAPI-8 ACS.
//!
//! Safety rule for a machine whose boot disk sits on the same controller: this driver WRITES
//! only to a disk whose IDENTIFY serial number is exactly [`SCRATCH_SERIAL`]. Every other disk is
//! read, never written: [`AhciDisk::write_block`] refuses on a disk not opened as scratch.

use core::cell::Cell;
use core::marker::PhantomData;
use core::ptr::{read_volatile, write_volatile};

use crate::devirq::{judge_run, IrqProbe};
use crate::dma::DmaRegistry;
use crate::storage::{BlockDevice, Journal, StorageError, BLOCK_SIZE};
use crate::virtioblk::{CompletionWait, VirtioHal};

// HBA registers (§3.1).
pub const HBA_CAP: usize = 0x00;
pub const HBA_GHC: usize = 0x04;
pub const HBA_IS: usize = 0x08;
pub const HBA_PI: usize = 0x0C;
pub const HBA_VS: usize = 0x10;
const GHC_AE: u32 = 1 << 31;
/// GHC.IE (§3.1.2): the HBA may raise its interrupt at all.
const GHC_IE: u32 = 1 << 1;
// Port registers (§3.3), at 0x100 + port * 0x80.
pub const PORT_BASE: usize = 0x100;
pub const PORT_STRIDE: usize = 0x80;
pub const PX_CLB: usize = 0x00;
pub const PX_CLBU: usize = 0x04;
pub const PX_FB: usize = 0x08;
pub const PX_FBU: usize = 0x0C;
pub const PX_IS: usize = 0x10;
pub const PX_IE: usize = 0x14;
pub const PX_CMD: usize = 0x18;
pub const PX_TFD: usize = 0x20;
pub const PX_SIG: usize = 0x24;
pub const PX_SSTS: usize = 0x28;
pub const PX_SERR: usize = 0x30;
pub const PX_SCTL: usize = 0x2C;
pub const PX_SACT: usize = 0x34;
pub const PX_CI: usize = 0x38;
const CMD_ST: u32 = 1 << 0;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const TFD_ERR: u32 = 1 << 0;
const TFD_DRQ: u32 = 1 << 3;
const TFD_BSY: u32 = 1 << 7;
const IS_TFES: u32 = 1 << 30;
/// PxIS/PxIE bit 0 (§3.3.5): a D2H Register FIS arrived, how a non-NCQ command completes.
const IS_DHRS: u32 = 1 << 0;
/// PxIS/PxIE bit 3 (§3.3.5): a Set Device Bits FIS arrived, how a queued command completes.
const IS_SDBS: u32 = 1 << 3;
/// The fatal port conditions (§3.3.5): host bus fatal, host bus data, interface fatal, task file
/// error. They end a command, so they interrupt too and are never swallowed.
const IS_FATAL: u32 = IS_TFES | (1 << 29) | (1 << 28) | (1 << 27);
/// What this driver asks a port to interrupt for: a command's completion or a fatal condition.
const IE_COMPLETION: u32 = IS_DHRS | IS_FATAL;
/// CAP.SNCQ (§3.1.1): the HBA takes native queued commands.
const CAP_SNCQ: u32 = 1 << 30;
/// CAP.NCS (§3.1.1): command slots per port, zero-based.
const CAP_NCS_SHIFT: u32 = 8;
const CAP_NCS_MASK: u32 = 0x1F;
/// IDENTIFY word 75 (ACS-2 §7.12): the disk's queue depth, zero-based; word 76 bit 8: NCQ.
const ID_QUEUE_DEPTH_MASK: u16 = 0x1F;
const ID_SATA_NCQ: u16 = 1 << 8;
/// PxSCTL.DET (§3.3.11): the interface initialisation field, and its COMRESET value.
const SCTL_DET_MASK: u32 = 0xF;
const SCTL_DET_COMRESET: u32 = 1;
/// Dwords of one command header in the command list (§4.2.2).
const HEADER_DWORDS: usize = 8;
/// The received Set Device Bits FIS inside the received-FIS area (§4.2.1).
const RFIS_SDB: usize = 0x58;
const SSTS_DET_PRESENT: u32 = 3; // device present, phy communication established
/// PxSIG of an ATA disk (§3.3.9; QEMU `SATA_SIGNATURE_DISK`).
pub const SIG_ATA: u32 = 0x0000_0101;

// FIS and commands.
const FIS_H2D: u8 = 0x27;
const ATA_IDENTIFY: u8 = 0xEC;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_EXT: u8 = 0xEA;
const ATA_READ_FPDMA_QUEUED: u8 = 0x60;
const ATA_WRITE_FPDMA_QUEUED: u8 = 0x61;
/// READ LOG EXT (ACS-2 §7.22), PIO data-in: the log address goes in LBA bits 7:0.
const ATA_READ_LOG_EXT: u8 = 0x2F;
/// The NCQ Command Error log (ACS-2 §A.14): one 512-byte page whose bytes sum to zero.
const LOG_NCQ_ERROR: u64 = 0x10;
const LOG_BYTES: usize = 512;
/// Its byte 0: bit 7 says the error was not a queued command's, bits 4:0 are the failed tag.
const LOG_NQ: u8 = 1 << 7;
const LOG_TAG_MASK: u8 = 0x1F;
const LOG_PAGES: u16 = 1;
/// The page's byte offsets: NQ and tag, the failed command's status and error registers, and its
/// LBA, least significant byte first.
const LOG_OFF_TAG: usize = 0;
const LOG_OFF_STATUS: usize = 2;
const LOG_OFF_ERROR: usize = 3;
const LOG_OFF_LBA: [usize; 6] = [4, 5, 6, 8, 9, 10];

/// Most queued commands behind one PxCI write (ADR-297); CAP.NCS and IDENTIFY word 75 may
/// allow fewer.
pub const AHCI_IN_FLIGHT: usize = 4;
/// Most blocks one queued command carries: one PRD entry and one data frame each.
pub const AHCI_RUN_BLOCKS: usize = 8;
const RUN_FRAMES: usize = AHCI_IN_FLIGHT * AHCI_RUN_BLOCKS;
/// Command table of slot `n` is `n * TABLE_STRIDE` into the table frame: 0x80 bytes of FIS and
/// reserved area, then the PRD entries, on the 128-byte boundary §4.2.3 asks.
const TABLE_STRIDE: usize = 0x200;
const PRD_OFF: usize = 0x80;
const PRD_BYTES: usize = 16;
const _: () = assert!(PRD_OFF + AHCI_RUN_BLOCKS * PRD_BYTES <= TABLE_STRIDE);
const _: () = assert!(AHCI_IN_FLIGHT * TABLE_STRIDE <= crate::dma::PAGE);
/// How long PxSCTL.DET = 1 is held for a COMRESET (§10.4.2 asks at least 1 ms).
const COMRESET_HOLD_NS: u64 = 1_000_000;

/// The serial number that marks a disk this driver may write. Nothing else is ever written.
pub const SCRATCH_SERIAL: &[u8] = b"ALETHEIA-SCRATCH";
const BUDGET_NS: u64 = 10_000_000_000;

pub trait Regs {
    fn r32(&self, off: usize) -> u32;
    fn w32(&self, off: usize, v: u32);
}

impl<T: Regs + ?Sized> Regs for &T {
    fn r32(&self, off: usize) -> u32 {
        (**self).r32(off)
    }
    fn w32(&self, off: usize, v: u32) {
        (**self).w32(off, v)
    }
}

/// ABAR (BAR5) through an identity-mapped device window.
#[derive(Clone, Copy)]
pub struct MmioRegs {
    base: usize,
}

impl MmioRegs {
    /// # Safety
    /// `base` must be the mapped ABAR of an AHCI controller, covering every implemented port.
    pub unsafe fn new(base: usize) -> Self {
        MmioRegs { base }
    }
}

impl Regs for MmioRegs {
    fn r32(&self, off: usize) -> u32 {
        // SAFETY: `new` requires a mapped ABAR; offsets stay below 0x1100.
        unsafe { read_volatile((self.base + off) as *const u32) }
    }
    fn w32(&self, off: usize, v: u32) {
        // SAFETY: as above.
        unsafe { write_volatile((self.base + off) as *mut u32, v) }
    }
}

/// Enable AHCI mode and list the implemented ports with an established link. Whether the device
/// is an ATA disk is only known after [`AhciDisk::open`] starts FIS receive: PxSIG holds the first
/// D2H FIS's signature (§3.3.9) and reads all-ones before one arrived.
pub fn disk_ports<R: Regs>(regs: &R) -> alloc::vec::Vec<u8> {
    regs.w32(HBA_GHC, regs.r32(HBA_GHC) | GHC_AE);
    let pi = regs.r32(HBA_PI);
    (0..32u8)
        .filter(|&p| pi & (1 << p) != 0)
        .filter(|&p| {
            let b = PORT_BASE + p as usize * PORT_STRIDE;
            regs.r32(b + PX_SSTS) & 0xF == SSTS_DET_PRESENT
        })
        .collect()
}

/// [`AhciDisk::open`]'s refusal for a port whose device is not an ATA disk (ATAPI, port
/// multiplier): callers skip such a port rather than fail the controller.
pub const NOT_ATA: &str = "ahci: the port's device is not an ATA disk";

fn wait<H: VirtioHal>(mut done: impl FnMut() -> bool) -> bool {
    let started = H::now_ns();
    while !done() {
        if H::now_ns().wrapping_sub(started) > BUDGET_NS {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

/// The queued command a disk named as failed, from its NCQ error log (ADR-302). `status`, `error`
/// and `lba` are the disk's own words, for a report only: nothing indexes with them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NcqError {
    pub tag: u8,
    pub status: u8,
    pub error: u8,
    pub lba: u64,
}

/// One ATA disk behind one AHCI port.
pub struct AhciDisk<H: VirtioHal, R: Regs> {
    regs: R,
    port: usize,
    list: usize,
    table: usize,
    data: usize,
    sector: usize,
    sectors: u64,
    scratch: bool,
    serial: [u8; 20],
    model: [u8; 40],
    dma: DmaRegistry,
    issued: Cell<u64>,
    /// PxIE and GHC.IE are programmed for this port (ADR-264): completions may interrupt.
    irq_armed: Cell<bool>,
    /// How a command waits for its completion: `None` spins, `Some(wait)` hands each look to the
    /// platform, which sleeps until the HBA's interrupt (ADR-264).
    wait: Option<CompletionWait>,
    /// Commands completed through the platform's wait, and by spinning.
    slept: Cell<u64>,
    polled: Cell<u64>,
    /// Diagnostic for the lost-wakeup proof (see `Nvme::race_read_block`).
    stale_look: Cell<bool>,
    /// A command was issued and never properly finished: the HBA may still own slot 0, its table
    /// and the data frame, which the next command would rewrite under it (ADR-266).
    wedged: Cell<bool>,
    /// How long one command may take, [`BUDGET_NS`] unless a proof tightens it.
    budget_ns: Cell<u64>,
    /// Queued commands one run may have in flight; 0 where the HBA or the disk has no NCQ.
    depth: usize,
    /// The data frames of the queued slots, [`AHCI_RUN_BLOCKS`] per slot.
    run: [usize; RUN_FRAMES],
    /// A queued command failed or was left behind: the disk itself may still hold it, so the
    /// next reset must be a COMRESET.
    queued_fault: Cell<bool>,
    /// What the NCQ error log named after the last failed queued batch.
    ncq_error: Cell<Option<NcqError>>,
    _hal: PhantomData<H>,
}

/// ATA strings are byte-swapped within each 16-bit word (ACS-2 §7.12.7.1).
fn ata_string(src: &[u8], out: &mut [u8]) {
    for (i, pair) in src.chunks(2).enumerate() {
        out[2 * i] = pair[1];
        out[2 * i + 1] = pair[0];
    }
}

impl<H: VirtioHal, R: Regs> AhciDisk<H, R> {
    /// Stop the port, publish its command list, FIS area and table, start it, IDENTIFY the disk.
    ///
    /// # Safety
    /// `regs` must reach the controller's ABAR, `port` must be a port [`disk_ports`] listed, and
    /// `H::alloc_frame` must return zeroed identity-mapped frames this kernel owns exclusively.
    pub unsafe fn open(regs: R, port: u8) -> Result<Self, &'static str> {
        let pb = PORT_BASE + port as usize * PORT_STRIDE;
        // §10.1.2: the port must be idle before CLB/FB change.
        let cmd = regs.r32(pb + PX_CMD);
        if cmd & CMD_ST != 0 {
            regs.w32(pb + PX_CMD, cmd & !CMD_ST);
        }
        if !wait::<H>(|| regs.r32(pb + PX_CMD) & CMD_CR == 0) {
            return Err("ahci: the port's command engine did not stop");
        }
        let cmd = regs.r32(pb + PX_CMD);
        if cmd & CMD_FRE != 0 {
            regs.w32(pb + PX_CMD, cmd & !CMD_FRE);
        }
        if !wait::<H>(|| regs.r32(pb + PX_CMD) & CMD_FR == 0) {
            return Err("ahci: the port's FIS receive engine did not stop");
        }

        let mut dma = DmaRegistry::new();
        let mut frame = |owner| -> Result<usize, &'static str> {
            let f = H::alloc_frame().ok_or("ahci: frame allocator exhausted")?;
            dma.register(f, crate::dma::PAGE, owner)
                .map_err(|_| "ahci: a frame was refused as a DMA region")?;
            Ok(f)
        };
        let list = frame("ahci.cmd-list+fis")?; // command list at +0 (1 KiB), received FIS at +0x400
        let table = frame("ahci.cmd-table")?;
        let data = frame("ahci.data")?;

        regs.w32(pb + PX_CLB, list as u32);
        regs.w32(pb + PX_CLBU, (list as u64 >> 32) as u32);
        regs.w32(pb + PX_FB, (list + 0x400) as u32);
        regs.w32(pb + PX_FBU, ((list + 0x400) as u64 >> 32) as u32);
        regs.w32(pb + PX_SERR, u32::MAX);
        regs.w32(pb + PX_IE, 0);
        regs.w32(pb + PX_IS, u32::MAX);
        regs.w32(pb + PX_CMD, regs.r32(pb + PX_CMD) | CMD_FRE);
        if !wait::<H>(|| regs.r32(pb + PX_TFD) & (TFD_BSY | TFD_DRQ) == 0) {
            return Err("ahci: the disk stayed busy");
        }
        // The signature arrives with the device's first D2H FIS, now that FRE is on.
        // ponytail: the port's three frames stay allocated on this refusal (a few per boot, one per
        // non-disk port); return them to the allocator if ports ever come and go at run time.
        if !wait::<H>(|| regs.r32(pb + PX_SIG) != u32::MAX) || regs.r32(pb + PX_SIG) != SIG_ATA {
            regs.w32(pb + PX_CMD, regs.r32(pb + PX_CMD) & !CMD_FRE);
            return Err(NOT_ATA);
        }
        regs.w32(pb + PX_CMD, regs.r32(pb + PX_CMD) | CMD_ST);

        let mut d = AhciDisk {
            regs,
            port: pb,
            list,
            table,
            data,
            sector: 512,
            sectors: 0,
            scratch: false,
            serial: [0; 20],
            model: [0; 40],
            dma,
            issued: Cell::new(0),
            irq_armed: Cell::new(false),
            wait: None,
            slept: Cell::new(0),
            polled: Cell::new(0),
            stale_look: Cell::new(false),
            wedged: Cell::new(false),
            budget_ns: Cell::new(BUDGET_NS),
            depth: 0,
            run: [0; RUN_FRAMES],
            queued_fault: Cell::new(false),
            ncq_error: Cell::new(None),
            _hal: PhantomData,
        };
        d.command(ATA_IDENTIFY, 0, 0, 512, false)
            .map_err(|_| "ahci: IDENTIFY DEVICE failed")?;
        let id = core::slice::from_raw_parts(data as *const u8, 512);
        let word = |w: usize| u16::from_le_bytes([id[2 * w], id[2 * w + 1]]);
        if word(83) & (1 << 10) == 0 {
            return Err("ahci: disk does not support 48-bit LBA - fail closed");
        }
        let sectors = (0..4).fold(0u64, |a, i| a | (word(100 + i) as u64) << (16 * i));
        let w106 = word(106);
        let sector = if w106 & 0xC000 == 0x4000 && w106 & (1 << 12) != 0 {
            2 * (word(117) as usize | (word(118) as usize) << 16)
        } else {
            512
        };
        if sector != 512 && sector != 4096 {
            return Err("ahci: logical sector size is neither 512 B nor 4 KiB - fail closed");
        }
        if sectors == 0 {
            return Err("ahci: disk reports zero sectors");
        }
        ata_string(&id[20..40], &mut d.serial);
        ata_string(&id[54..94], &mut d.model);
        d.sector = sector;
        d.sectors = sectors;
        let s = &d.serial;
        let end = s
            .iter()
            .rposition(|&c| c != b' ' && c != 0)
            .map_or(0, |e| e + 1);
        let start = s.iter().position(|&c| c != b' ').unwrap_or(end);
        d.scratch = &s[start..end] == SCRATCH_SERIAL;
        // NCQ only when both ends say so: CAP.SNCQ, and IDENTIFY word 76 bit 8 (a word of all
        // ones is no answer). Depth is bounded by the HBA's slots (CAP.NCS) and word 75.
        let cap = d.regs.r32(HBA_CAP);
        let w76 = word(76);
        if cap & CAP_SNCQ != 0 && w76 != 0xFFFF && w76 & ID_SATA_NCQ != 0 {
            let slots = ((cap >> CAP_NCS_SHIFT) & CAP_NCS_MASK) as usize + 1;
            let queue = (word(75) & ID_QUEUE_DEPTH_MASK) as usize + 1;
            d.depth = AHCI_IN_FLIGHT.min(slots).min(queue);
            for f in d.run.iter_mut().take(d.depth * AHCI_RUN_BLOCKS) {
                *f = H::alloc_frame().ok_or("ahci: frame allocator exhausted")?;
                d.dma
                    .register(*f, crate::dma::PAGE, "ahci.run-data")
                    .map_err(|_| "ahci: a frame was refused as a DMA region")?;
            }
        }
        Ok(d)
    }

    /// Issue one command in slot 0 with at most one PRD entry over the data frame; poll to completion.
    unsafe fn command(
        &self,
        op: u8,
        lba: u64,
        count: u16,
        bytes: usize,
        write: bool,
    ) -> Result<(), StorageError> {
        if self.wedged.get() {
            return Err(StorageError::Device);
        }
        if bytes > 0 && !self.dma.visible(self.data, bytes) {
            return Err(StorageError::Device);
        }
        let t = self.table;
        core::ptr::write_bytes(t as *mut u8, 0, 0x90);
        let fis = t as *mut u8;
        write_volatile(fis, FIS_H2D);
        write_volatile(fis.add(1), 0x80); // C: this FIS carries a command
        write_volatile(fis.add(2), op);
        for i in 0..3 {
            write_volatile(fis.add(4 + i), (lba >> (8 * i)) as u8);
            write_volatile(fis.add(8 + i), (lba >> (8 * (i + 3))) as u8);
        }
        write_volatile(fis.add(7), 0x40); // device: LBA mode
        write_volatile(fis.add(12), count as u8);
        write_volatile(fis.add(13), (count >> 8) as u8);
        let prdtl = if bytes > 0 {
            write_volatile((t + 0x80) as *mut u64, self.data as u64);
            write_volatile((t + 0x8C) as *mut u32, (bytes - 1) as u32);
            1u32
        } else {
            0
        };
        // Command header 0 (§4.2.2): CFL = 5 dwords, W, PRDTL; PRDBC cleared; CTBA.
        let h = self.list as *mut u32;
        write_volatile(h, 5 | (write as u32) << 6 | prdtl << 16);
        write_volatile(h.add(1), 0);
        write_volatile(h.add(2), t as u32);
        write_volatile(h.add(3), (t as u64 >> 32) as u32);
        H::barrier();
        let pb = self.port;
        // PIO data-in raises no D2H Register FIS, so the error log is always polled.
        let wait = self.wait.filter(|_| op != ATA_READ_LOG_EXT);
        let waited = wait.is_some();
        if waited {
            // Interrupt mode: completion status is the interrupt's own, cleared only by the
            // acknowledgement below, so a stale bit is a missed acknowledgement, not something to
            // wipe before the next command hides it: this command is refused, naming it. The
            // refusal then acknowledges what it saw (PxIS, then the HBA's IS bit, as below) so one
            // late or extra D2H FIS fails one command and does not wedge the disk for good.
            // Bits that cannot interrupt (PIO setup, PRD done...) are not ours to keep.
            let stale = self.regs.r32(pb + PX_IS);
            if stale & IE_COMPLETION != 0 {
                self.regs.w32(pb + PX_IS, stale);
                self.regs.w32(HBA_IS, 1 << self.port_index());
                return Err(StorageError::Device);
            }
            self.regs.w32(pb + PX_IS, stale);
        } else {
            self.regs.w32(pb + PX_IS, u32::MAX);
        }
        self.regs.w32(pb + PX_CI, 1);
        self.issued.set(self.issued.get() + 1);
        let mut failed = false;
        let budget = self.budget_ns.get();
        let started = H::now_ns();
        // Polled: the command slot clears (or the task file fails). Interrupt mode: the status the
        // interrupt reports (a completion or a fatal condition) is what the wait is woken for.
        let posted = || {
            let is = self.regs.r32(pb + PX_IS);
            if waited {
                is & IE_COMPLETION != 0
            } else {
                is & IS_TFES != 0 || self.regs.r32(pb + PX_CI) & 1 == 0
            }
        };
        // Whether this command really entered the platform's wait: that call, not the
        // configuration (`waited`), credits it as completed through the wait (`slept`). The wait is
        // entered once BEFORE the first look; its own check (interrupts off) finds a completion that
        // is already there and returns without sleeping, so an early completion is still proved to
        // have gone through the platform and a driver that spins instead cannot be credited.
        let mut entered = false;
        let done = loop {
            if let Some(wait) = wait {
                entered = true;
                wait(&|| {
                    if self.stale_look.replace(false) {
                        // The lost-wakeup window: the completion lands between the wait's check
                        // and its sleep; report the stale "not ready" the check would have seen.
                        while !posted() && H::now_ns().wrapping_sub(started) <= budget {
                            core::hint::spin_loop();
                        }
                        return false;
                    }
                    posted()
                });
            }
            if posted() {
                break true;
            }
            if H::now_ns().wrapping_sub(started) > budget {
                break false;
            }
            if !waited {
                core::hint::spin_loop();
            }
        };
        let status = self.regs.r32(pb + PX_IS);
        if waited {
            // The acknowledgement, in the order the specification gives (§10.1.2): PxIS first, then
            // the HBA's IS bit for this port. Both are write-1-to-clear. With IS left set, a
            // message-signalled HBA raises nothing for the next completion.
            self.regs.w32(pb + PX_IS, status);
            self.regs.w32(HBA_IS, 1 << self.port_index());
        }
        failed |= status & IS_FATAL != 0;
        let counter = if entered { &self.slept } else { &self.polled };
        counter.set(counter.get() + 1);
        H::barrier();
        let tfd = self.regs.r32(pb + PX_TFD);
        // A slot the HBA has not released is still its: the next command would rewrite the table
        // and the data frame under it, and could take this one's late completion for its own. A
        // task-file error leaves the slot set too (AHCI 1.3.1 §5.3.16.5: the HBA waits for
        // software to clear PxCMD.ST), so it wedges as well, and `reset` is §6.2.2.1's recovery.
        if !done || self.regs.r32(pb + PX_CI) & 1 != 0 {
            self.wedged.set(true);
            return Err(StorageError::Device);
        }
        if failed || tfd & (TFD_ERR | TFD_BSY) != 0 {
            return Err(StorageError::Device);
        }
        // Bytes the HBA reports moving must be exactly what the PRD asked for.
        if bytes > 0 && read_volatile(h.add(1)) as usize != bytes {
            return Err(StorageError::Device);
        }
        Ok(())
    }

    pub fn is_scratch(&self) -> bool {
        self.scratch
    }
    pub fn serial(&self) -> &[u8; 20] {
        &self.serial
    }
    pub fn model(&self) -> &[u8; 40] {
        &self.model
    }
    pub fn sector_bytes(&self) -> usize {
        self.sector
    }
    pub fn sectors(&self) -> u64 {
        self.sectors
    }
    /// Commands sent to the disk so far.
    pub fn issued(&self) -> u64 {
        self.issued.get()
    }

    /// Bring a wedged (or healthy) port back (ADR-266) by AHCI 1.3.1 §6.2.2.1's non-queued error
    /// recovery, an engine restart rather than §10.4.2's COMRESET: stop the command engine, which
    /// clears PxCI and ends what the slot held (§3.3.14), wait for PxCMD.CR = 0,
    /// clear the port's error and status bits (and the HBA's IS bit when the port interrupts), and
    /// start the engine again once the disk is idle. The frames stay where they are; nothing is
    /// allocated. A disk still busy after its engine stopped needs a COMRESET, which this driver
    /// does not issue: that is refused by name and the port stays wedged.
    pub fn reset(&self) -> Result<(), &'static str> {
        self.restart(self.queued_fault.get())
    }

    /// [`Self::reset`], with or without the COMRESET: reading the NCQ error log needs the engine
    /// restarted but the disk not yet reset.
    fn restart(&self, comreset: bool) -> Result<(), &'static str> {
        let pb = self.port;
        self.wedged.set(true);
        self.regs
            .w32(pb + PX_CMD, self.regs.r32(pb + PX_CMD) & !CMD_ST);
        if !wait::<H>(|| self.regs.r32(pb + PX_CMD) & CMD_CR == 0) {
            return Err("ahci: the port's command engine did not stop");
        }
        // A disk that failed or kept a queued command aborts or still runs it until it is reset
        // (§6.2.2.2; COMRESET rather than reading the NCQ error log, which also covers silence).
        // A reported error has its log read first, to name the command (ADR-302).
        if comreset {
            let sctl = self.regs.r32(pb + PX_SCTL) & !SCTL_DET_MASK;
            self.regs.w32(pb + PX_SCTL, sctl | SCTL_DET_COMRESET);
            let held = H::now_ns();
            while H::now_ns().wrapping_sub(held) < COMRESET_HOLD_NS {
                core::hint::spin_loop();
            }
            self.regs.w32(pb + PX_SCTL, sctl);
            if !wait::<H>(|| self.regs.r32(pb + PX_SSTS) & 0xF == SSTS_DET_PRESENT) {
                return Err("ahci: the link did not come back after a COMRESET");
            }
        }
        self.regs.w32(pb + PX_SERR, u32::MAX);
        self.regs.w32(pb + PX_IS, u32::MAX);
        if self.irq_armed.get() {
            self.regs.w32(HBA_IS, 1 << self.port_index());
        }
        if !wait::<H>(|| self.regs.r32(pb + PX_TFD) & (TFD_BSY | TFD_DRQ) == 0) {
            return Err("ahci: the disk stayed busy after its port stopped (it needs a COMRESET)");
        }
        self.regs
            .w32(pb + PX_CMD, self.regs.r32(pb + PX_CMD) | CMD_ST);
        self.wedged.set(false);
        self.queued_fault.set(false);
        Ok(())
    }

    /// Whether every command is refused until [`Self::reset`].
    pub fn is_wedged(&self) -> bool {
        self.wedged.get()
    }

    /// Tighten (or restore, with `None`) the per-command completion budget.
    pub fn set_completion_budget_ns(&self, ns: Option<u64>) {
        self.budget_ns.set(ns.unwrap_or(BUDGET_NS));
    }

    /// This port's number on the HBA (the bit of its IS register).
    fn port_index(&self) -> usize {
        (self.port - PORT_BASE) / PORT_STRIDE
    }

    /// Let this port's completions interrupt (ADR-264): clear whatever status polling left (PxIS,
    /// then the HBA's IS bit, write-1-to-clear), unmask the completion and fatal conditions in
    /// PxIE, then set GHC.IE. Needs the HBA's message path (MSI) programmed by the caller before
    /// the first command waits on it. Idempotent.
    pub fn enable_interrupts(&self) {
        let pb = self.port;
        self.regs.w32(pb + PX_IS, u32::MAX);
        self.regs.w32(HBA_IS, 1 << self.port_index());
        self.regs.w32(pb + PX_IE, IE_COMPLETION | IS_SDBS);
        self.regs.w32(HBA_GHC, self.regs.r32(HBA_GHC) | GHC_IE);
        self.irq_armed.set(true);
    }

    /// Wait for completions through `wait` (sleeping until the HBA's interrupt) instead of
    /// spinning, or spin again with `None`. Refuses by name a port whose interrupts were never
    /// enabled: a wait there could only ever end on the clock.
    pub fn set_completion_wait(
        &mut self,
        wait: Option<CompletionWait>,
    ) -> Result<(), &'static str> {
        if wait.is_some() && !self.irq_armed.get() {
            return Err(
                "ahci: the port's interrupts are not enabled - a wait could never be woken",
            );
        }
        self.wait = wait;
        Ok(())
    }

    /// Commands completed through the platform's wait, and by spinning.
    pub fn completion_counts(&self) -> (u64, u64) {
        (self.slept.get(), self.polled.get())
    }

    /// Whether this port's completions go through a platform wait.
    pub fn waits_on_platform(&self) -> bool {
        self.wait.is_some()
    }

    /// `(HBA IS bit for this port, PxIS)` as the hardware holds them: both zero once a completion
    /// has been acknowledged.
    pub fn interrupt_status(&self) -> (u32, u32) {
        let is = self.regs.r32(HBA_IS) & (1 << self.port_index());
        (is, self.regs.r32(self.port + PX_IS))
    }

    /// Read sector 0 with a deliberately stale first look at the port's status: the wait's check
    /// finds the completion already landed (its interrupt latched) and still reports "not ready".
    pub fn race_read_first_sector(&self, out: &mut [u8; 512]) -> Result<(), StorageError> {
        self.stale_look.set(true);
        let r = self.read_first_sector(out);
        self.stale_look.set(false);
        r
    }

    pub fn dma_gate_refuses_unregistered(&self) -> bool {
        !self.dma.visible(0x7fff_0000_0000, 64)
            && !self.dma.visible(self.data, crate::dma::PAGE * 2)
            && self.dma.live_regions() == self.regions()
    }

    /// DMA regions this disk registered: list, table, data, and the queued slots' frames.
    fn regions(&self) -> usize {
        3 + self.depth * AHCI_RUN_BLOCKS
    }

    /// Queued commands a run has in flight at most; 0 means one command per block.
    pub fn queue_depth(&self) -> usize {
        self.depth
    }

    /// Read the disk's first 512 bytes (sector 0, or the head of the first 4 KiB sector).
    pub fn read_first_sector(&self, out: &mut [u8; 512]) -> Result<(), StorageError> {
        // SAFETY: data frame is ours; one command in flight.
        unsafe {
            self.command(ATA_READ_DMA_EXT, 0, 1, self.sector, false)?;
            out.copy_from_slice(core::slice::from_raw_parts(self.data as *const u8, 512));
        }
        Ok(())
    }

    /// Write slot `tag`'s command: READ FPDMA QUEUED of `blocks` blocks from `lba` into the
    /// slot's own frames (§5.5; ACS-2 §7.34: count in Features, tag in Count bits 7:3), or WRITE
    /// FPDMA QUEUED (ACS-2 §7.63, the same fields) from them.
    unsafe fn queue_rw(
        &self,
        tag: usize,
        lba: u64,
        blocks: usize,
        write: bool,
    ) -> Result<(), StorageError> {
        let frames = &self.run[tag * AHCI_RUN_BLOCKS..][..blocks];
        if frames.iter().any(|&f| !self.dma.visible(f, BLOCK_SIZE)) {
            return Err(StorageError::Device);
        }
        let t = self.table + tag * TABLE_STRIDE;
        core::ptr::write_bytes(t as *mut u8, 0, PRD_OFF + blocks * PRD_BYTES);
        let fis = t as *mut u8;
        let count = blocks as u64 * self.per_block();
        write_volatile(fis, FIS_H2D);
        write_volatile(fis.add(1), 0x80);
        let op = if write {
            ATA_WRITE_FPDMA_QUEUED
        } else {
            ATA_READ_FPDMA_QUEUED
        };
        write_volatile(fis.add(2), op);
        write_volatile(fis.add(3), count as u8);
        write_volatile(fis.add(11), (count >> 8) as u8);
        for i in 0..3 {
            write_volatile(fis.add(4 + i), (lba >> (8 * i)) as u8);
            write_volatile(fis.add(8 + i), (lba >> (8 * (i + 3))) as u8);
        }
        write_volatile(fis.add(7), 0x40);
        write_volatile(fis.add(12), (tag << 3) as u8);
        for (i, &f) in frames.iter().enumerate() {
            let prd = t + PRD_OFF + i * PRD_BYTES;
            write_volatile(prd as *mut u64, f as u64);
            write_volatile((prd + 12) as *mut u32, (BLOCK_SIZE - 1) as u32);
        }
        let h = (self.list as *mut u32).add(tag * HEADER_DWORDS);
        write_volatile(h, 5 | (write as u32) << 6 | (blocks as u32) << 16);
        write_volatile(h.add(1), 0);
        write_volatile(h.add(2), t as u32);
        write_volatile(h.add(3), (t as u64 >> 32) as u32);
        Ok(())
    }

    /// Issue the `n` queued commands written into slots `0..n` and wait for all of them. A
    /// command is complete when PxSACT has dropped its bit and a Set Device Bits FIS arrived. The
    /// arrival is read from PxIS, not from the FIS in memory: VirtualBox leaves its type byte 0.
    /// Completions come in any order. PRDBC is not relied on for queued commands.
    unsafe fn run_queued(&self, n: usize) -> Result<(), StorageError> {
        let pb = self.port;
        let issued = u32::MAX >> (32 - n);
        let sdb = self.list + 0x400 + RFIS_SDB;
        write_volatile(sdb as *mut u64, 0);
        let waited = self.wait.is_some();
        let stale = self.regs.r32(pb + PX_IS);
        self.regs.w32(pb + PX_IS, stale);
        if waited && stale & (IE_COMPLETION | IS_SDBS) != 0 {
            self.regs.w32(HBA_IS, 1 << self.port_index());
            return Err(StorageError::Device);
        }
        H::barrier();
        // PxSACT before PxCI (§5.5.1).
        self.regs.w32(pb + PX_SACT, issued);
        self.regs.w32(pb + PX_CI, issued);
        self.issued.set(self.issued.get() + n as u64);
        let budget = self.budget_ns.get();
        let started = H::now_ns();
        let mut status = 0;
        let mut entered = false;
        // `Some(true)`: every command done. `Some(false)`: the disk claimed a tag never
        // issued. `None`: the budget ran out.
        let outcome = loop {
            if let Some(wait) = self.wait {
                entered = true;
                wait(&|| {
                    self.regs.r32(pb + PX_IS) & (IS_SDBS | IS_FATAL) != 0
                        || self.regs.r32(pb + PX_SACT) & issued == 0
                });
            }
            // Acknowledge BEFORE reading PxSACT, so a completion after the read raises a new
            // interrupt (PxIS first, then the HBA's IS bit, §10.1.2).
            let is = self.regs.r32(pb + PX_IS);
            status |= is;
            if waited && is != 0 {
                self.regs.w32(pb + PX_IS, is);
                self.regs.w32(HBA_IS, 1 << self.port_index());
            }
            let active = self.regs.r32(pb + PX_SACT);
            H::barrier();
            let claimed = read_volatile((sdb + 4) as *const u32);
            if claimed & !issued != 0 || active & !issued != 0 {
                break Some(false);
            }
            if status & IS_FATAL != 0 || (active == 0 && status & IS_SDBS != 0) {
                break Some(true);
            }
            if H::now_ns().wrapping_sub(started) > budget {
                break None;
            }
            if !waited {
                core::hint::spin_loop();
            }
        };
        // A completion may have landed between the loop's acknowledgement and its PxSACT read:
        // take it now, or PxIS and the HBA's IS bit stay set and no later command interrupts.
        let last = self.regs.r32(pb + PX_IS);
        status |= last;
        if waited {
            self.regs.w32(pb + PX_IS, last);
            self.regs.w32(HBA_IS, 1 << self.port_index());
        }
        let counter = if entered { &self.slept } else { &self.polled };
        counter.set(counter.get() + n as u64);
        let error = status & IS_FATAL != 0 || self.regs.r32(pb + PX_TFD) & TFD_ERR != 0;
        let held = self.regs.r32(pb + PX_CI) | self.regs.r32(pb + PX_SACT);
        if outcome == Some(true) && !error && held & issued == 0 {
            return Ok(());
        }
        // Every command of the batch is failed. Silence and a protocol violation leave the port
        // wedged (ADR-266); a reported error is recovered from at once (§6.2.2.2).
        self.wedged.set(true);
        self.queued_fault.set(true);
        self.ncq_error.set(None);
        if outcome == Some(true) && error {
            // The engine restart ends the slots; the log is then the only command outstanding.
            if self.restart(false).is_ok() {
                self.ncq_error.set(self.read_ncq_error(issued));
                self.wedged.set(true);
                self.queued_fault.set(true);
            }
            let _ = self.reset(); // a refused reset leaves the port wedged
        }
        Err(StorageError::Device)
    }

    /// The failed command by the disk's NCQ error log, `None` where the disk will not say or
    /// says something that cannot be: a bad checksum, a non-queued error, a tag not in `issued`,
    /// a status without ERR (which an all-zero page, checksum and all, would pass as tag 0).
    unsafe fn read_ncq_error(&self, issued: u32) -> Option<NcqError> {
        self.command(ATA_READ_LOG_EXT, LOG_NCQ_ERROR, LOG_PAGES, LOG_BYTES, false)
            .ok()?;
        let log = core::slice::from_raw_parts(self.data as *const u8, LOG_BYTES);
        let tag = log[LOG_OFF_TAG] & LOG_TAG_MASK;
        if log.iter().fold(0u8, |a, &b| a.wrapping_add(b)) != 0
            || log[LOG_OFF_TAG] & LOG_NQ != 0
            || u32::from(log[LOG_OFF_STATUS]) & TFD_ERR == 0
            || issued & (1 << tag) == 0
        {
            return None;
        }
        let lba = LOG_OFF_LBA
            .iter()
            .rev()
            .fold(0, |a, &i| a << 8 | log[i] as u64);
        Some(NcqError {
            tag,
            status: log[LOG_OFF_STATUS],
            error: log[LOG_OFF_ERROR],
            lba,
        })
    }

    /// What the NCQ error log named after the last failed queued batch, if it was readable.
    pub fn last_ncq_error(&self) -> Option<NcqError> {
        self.ncq_error.get()
    }

    /// Read `out` from block `start` with `depth` queued commands in flight (ADR-297), or one
    /// command per block where there is no NCQ. A batch's bytes reach `out` only once every
    /// command of it has succeeded.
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
        if self.depth == 0 {
            for (i, blk) in out.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
                self.read_block(start + i, blk)?;
            }
            return Ok(());
        }
        // Before any frame or table is written: a wedged port's may still be the HBA's.
        if self.wedged.get() {
            return Err(StorageError::Device);
        }
        let per = AHCI_RUN_BLOCKS;
        let depth = depth.clamp(1, self.depth);
        for (c, batch) in out.chunks_mut(depth * per * BLOCK_SIZE).enumerate() {
            let first = start + c * depth * per;
            let mut n = 0;
            for (tag, run) in batch.chunks(per * BLOCK_SIZE).enumerate() {
                let lba = (first + tag * per) as u64 * self.per_block();
                // SAFETY: our frames and tables, and no command is outstanding.
                unsafe { self.queue_rw(tag, lba, run.len() / BLOCK_SIZE, false)? };
                n += 1;
            }
            // SAFETY: slots `0..n` were just written.
            unsafe { self.run_queued(n)? };
            for (b, blk) in batch.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
                // SAFETY: our identity-mapped frame, and its command has completed.
                blk.copy_from_slice(unsafe {
                    core::slice::from_raw_parts(self.run[b] as *const u8, BLOCK_SIZE)
                });
            }
        }
        Ok(())
    }

    /// One block by WRITE DMA EXT, on the scratch disk only.
    fn write_one(&self, idx: usize, buf: &[u8]) -> Result<(), StorageError> {
        if !self.scratch {
            return Err(StorageError::Device); // never write a disk not marked scratch
        }
        let lba = self.check(idx, buf.len())?;
        // SAFETY: our data frame, one command in flight.
        unsafe {
            core::slice::from_raw_parts_mut(self.data as *mut u8, BLOCK_SIZE).copy_from_slice(buf);
            self.command(
                ATA_WRITE_DMA_EXT,
                lba,
                self.per_block() as u16,
                BLOCK_SIZE,
                true,
            )
        }
    }

    /// Write `blocks` from block `start` with `depth` queued commands in flight (ADR-302), or one
    /// command per block where `depth` is 0 or there is no NCQ. No order inside the run; after
    /// an error any subset may have landed, and no further batch is posted.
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
        if depth == 0 || self.depth == 0 {
            for (i, blk) in blocks.iter().enumerate() {
                self.write_one(start + i, &blk[..])?;
            }
            return Ok(());
        }
        // Before any frame or table is written: a wedged port's may still be the HBA's.
        if self.wedged.get() {
            return Err(StorageError::Device);
        }
        let per = AHCI_RUN_BLOCKS;
        let depth = depth.min(self.depth);
        for (c, batch) in blocks.chunks(depth * per).enumerate() {
            let first = start + c * depth * per;
            for (&frame, blk) in self.run.iter().zip(batch) {
                // SAFETY: our identity-mapped frame, and no command is outstanding.
                unsafe {
                    core::slice::from_raw_parts_mut(frame as *mut u8, BLOCK_SIZE)
                        .copy_from_slice(&blk[..]);
                }
            }
            let mut n = 0;
            for (tag, run) in batch.chunks(per).enumerate() {
                let lba = (first + tag * per) as u64 * self.per_block();
                // SAFETY: our frames and tables, and no command is outstanding.
                unsafe { self.queue_rw(tag, lba, run.len(), true)? };
                n += 1;
            }
            // SAFETY: slots `0..n` were just written.
            unsafe { self.run_queued(n)? };
        }
        Ok(())
    }

    /// Time `out.len() / BLOCK_SIZE` blocks from `start` as [`Self::time_reads`] does, for writes.
    /// Scratch disk only, and it writes back the bytes it first read, so no content changes.
    pub fn time_writes(&self, start: usize, out: &mut [u8]) -> Option<(u64, u64, u64)> {
        if self.depth == 0 || !self.scratch {
            return None;
        }
        self.read_runs(start, out, self.depth).ok()?;
        let blocks: alloc::vec::Vec<&[u8; BLOCK_SIZE]> =
            out.as_chunks::<BLOCK_SIZE>().0.iter().collect();
        let t0 = H::now_ns();
        self.write_runs(start, &blocks, 0).ok()?;
        let t1 = H::now_ns();
        self.write_runs(start, &blocks, 1).ok()?;
        let t2 = H::now_ns();
        self.write_runs(start, &blocks, self.depth).ok()?;
        let t3 = H::now_ns();
        Some((
            t1.wrapping_sub(t0),
            t2.wrapping_sub(t1),
            t3.wrapping_sub(t2),
        ))
    }

    /// Time `out.len() / BLOCK_SIZE` blocks from `start` one command per block, then queued with
    /// one command in flight, then with the whole depth, in nanoseconds. Reported, never gated.
    pub fn time_reads(&self, start: usize, out: &mut [u8]) -> Option<(u64, u64, u64)> {
        if self.depth == 0 {
            return None;
        }
        let t0 = H::now_ns();
        for (i, blk) in out.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
            self.read_block(start + i, blk).ok()?;
        }
        let t1 = H::now_ns();
        self.read_runs(start, out, 1).ok()?;
        let t2 = H::now_ns();
        self.read_runs(start, out, self.depth).ok()?;
        let t3 = H::now_ns();
        Some((
            t1.wrapping_sub(t0),
            t2.wrapping_sub(t1),
            t3.wrapping_sub(t2),
        ))
    }

    fn per_block(&self) -> u64 {
        (BLOCK_SIZE / self.sector) as u64
    }

    fn check(&self, idx: usize, len: usize) -> Result<u64, StorageError> {
        if len != BLOCK_SIZE {
            return Err(StorageError::BadBlockSize);
        }
        if idx >= self.num_blocks() {
            return Err(StorageError::OutOfRange);
        }
        Ok(idx as u64 * self.per_block())
    }
}

/// A dropped disk's port stops: command engine, then FIS receive, so no unsolicited FIS is DMA
/// nobody owns (ADR-228, the class of the e1000 fault in ADR-227).
impl<H: VirtioHal, R: Regs> Drop for AhciDisk<H, R> {
    fn drop(&mut self) {
        let pb = self.port;
        self.regs.w32(pb + PX_IE, 0); // no interrupt for a port nobody waits on
        self.regs
            .w32(pb + PX_CMD, self.regs.r32(pb + PX_CMD) & !CMD_ST);
        let _ = wait::<H>(|| self.regs.r32(pb + PX_CMD) & CMD_CR == 0);
        self.regs
            .w32(pb + PX_CMD, self.regs.r32(pb + PX_CMD) & !CMD_FRE);
    }
}

impl<H: VirtioHal, R: Regs> BlockDevice for AhciDisk<H, R> {
    fn num_blocks(&self) -> usize {
        (self.sectors / self.per_block()) as usize
    }
    fn read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        let lba = self.check(idx, buf.len())?;
        // SAFETY: as above.
        unsafe {
            self.command(
                ATA_READ_DMA_EXT,
                lba,
                self.per_block() as u16,
                BLOCK_SIZE,
                false,
            )?;
            buf.copy_from_slice(core::slice::from_raw_parts(
                self.data as *const u8,
                BLOCK_SIZE,
            ));
        }
        Ok(())
    }
    fn read_run(&self, start: usize, out: &mut [u8]) -> Result<(), StorageError> {
        self.read_runs(start, out, self.depth)
    }
    fn write_block(&mut self, idx: usize, buf: &[u8]) -> Result<(), StorageError> {
        self.write_one(idx, buf)
    }
    fn write_run(
        &mut self,
        start: usize,
        blocks: &[&[u8; BLOCK_SIZE]],
    ) -> Result<(), StorageError> {
        self.write_runs(start, blocks, self.depth)
    }
    fn flush(&mut self) -> Result<(), StorageError> {
        if !self.scratch {
            return Err(StorageError::Device);
        }
        // SAFETY: no data transfer.
        unsafe { self.command(ATA_FLUSH_EXT, 0, 0, 0, false) }
    }
}

/// The controller contract: every attached disk identified and read; the boot disk's first
/// sector carries the 0x55AA boot signature; the scratch disk carries the full storage suite.
pub fn device_suite<H: VirtioHal, R: Regs, F: FnMut(usize, bool, &str)>(
    disks: &mut [AhciDisk<H, R>],
    expect_scratch_blocks: usize,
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
    // Read-only group: holds on any machine with any SATA disk (ADR-228).
    check!("ahci: at least one ATA disk identified", !disks.is_empty());
    let mut sigs = 0;
    let mut reads = true;
    for d in disks.iter() {
        let mut s = [0u8; 512];
        reads &= d.read_first_sector(&mut s).is_ok();
        sigs += (s[510] == 0x55 && s[511] == 0xAA) as usize;
    }
    check!("ahci: every disk reads its first sector", reads);
    check!(
        "ahci: every disk's DMA gate denies an unregistered address (list, table and data registered)",
        disks.iter().all(|d| d.dma_gate_refuses_unregistered())
    );
    let mut over = [0u8; BLOCK_SIZE];
    check!(
        "ahci: a block past the end is refused without a command",
        disks.iter().all(|d| {
            let before = d.issued();
            d.read_block(d.num_blocks(), &mut over) == Err(StorageError::OutOfRange)
                && d.issued() == before
        })
    );
    let mut refused = true;
    for d in disks.iter_mut().filter(|d| !d.is_scratch()) {
        let before = d.issued();
        refused &= d.write_block(0, &[0u8; BLOCK_SIZE]).is_err()
            && d.write_run(0, &[&[0u8; BLOCK_SIZE]]).is_err()
            && d.issued() == before;
    }
    check!(
        "ahci: a write to any disk not marked scratch is refused without a command",
        refused
    );
    // ADR-266: a command left with the HBA wedges the port until a reset. A zero budget makes the
    // first look miss (the HBA moves the data after PxCI is written, not during the write); that
    // command then finishes late, in the slot, table and frame the next command would rewrite.
    // The wedge is set directly: provoking a real timeout here would race the HBA (one that
    // completes during the PxCI write never misses a look), and the hosted tests prove that a
    // command left with the device sets it. Two DIFFERENT blocks are read back, so a port that
    // answered with a stale block could not pass.
    let d = &disks[0];
    let (mut b0, mut b1) = ([0u8; BLOCK_SIZE], [0u8; BLOCK_SIZE]);
    let mut ok = d.read_block(0, &mut b0).is_ok() && d.read_block(1, &mut b1).is_ok();
    d.wedged.set(true);
    let before = d.issued();
    let mut b = [0u8; BLOCK_SIZE];
    ok &= d.read_block(1, &mut b).is_err() && d.issued() == before;
    ok &= d.reset().is_ok() && !d.is_wedged();
    ok &= d.read_block(1, &mut b).is_ok() && b == b1;
    ok &= d.read_block(0, &mut b).is_ok() && b == b0 && d.dma.live_regions() == d.regions();
    check!(
        "ahci: a wedged port refuses the next command before PxCI, and an engine restart brings it back reading the right blocks",
        ok
    );
    // Gate group: only where a disk carries the scratch serial. Elsewhere the read-only group is
    // the whole suite, and each VM gate pins which count it expects.
    let Some(dev) = disks.iter_mut().find(|d| d.is_scratch()) else {
        return Ok(n);
    };
    check!(
        "ahci: a disk written by another tool reads back its 0x55AA boot signature",
        sigs >= 1
    );
    check!(
        "ahci: scratch capacity matches the attached image geometry",
        dev.num_blocks() == expect_scratch_blocks
    );
    let last = dev.num_blocks() - 1;
    let mut ok = true;
    for blk in [crate::storage::DATA_START + 5, last] {
        let p: [u8; BLOCK_SIZE] = core::array::from_fn(|j| (j as u8) ^ (blk as u8) ^ 0x3c);
        let mut b = [0u8; BLOCK_SIZE];
        ok &= dev.write_block(blk, &p).is_ok()
            && dev.flush().is_ok()
            && dev.read_block(blk, &mut b).is_ok()
            && b == p;
    }
    check!(
        "ahci: write -> flush -> read-back (inner and LAST block) returns the bytes",
        ok
    );
    let (h1, h2) = (
        crate::storage::DATA_START + 10,
        crate::storage::DATA_START + 11,
    );
    let (a, b) = ([0xA1u8; BLOCK_SIZE], [0xB2u8; BLOCK_SIZE]);
    let committed = Journal::new()
        .commit(&mut *dev, &[(h1, a), (h2, b)])
        .is_ok();
    let mut rec = Journal::new();
    let replayed = rec.recover(&mut *dev) == Ok(true);
    check!(
        "ahci: journal commit + fresh recover reproduce state over the scratch disk",
        committed && replayed && rec.read(&*dev, h1) == Ok(a) && rec.read(&*dev, h2) == Ok(b)
    );
    // ADR-297: blocks that all differ, so a slot, PRD entry or order mistake cannot pass.
    let start = crate::storage::DATA_START + 12;
    let pattern = |blk: usize, j: usize| (j as u8) ^ (blk as u8).wrapping_mul(7) ^ 0xC5;
    let mut ok = true;
    for i in 0..RUN_PROOF_BLOCKS {
        let p: [u8; BLOCK_SIZE] = core::array::from_fn(|j| pattern(i, j));
        ok &= dev.write_block(start + i, &p).is_ok();
    }
    let mut run = alloc::vec![0u8; RUN_PROOF_BLOCKS * BLOCK_SIZE];
    for len in [1, AHCI_RUN_BLOCKS + 1, RUN_PROOF_BLOCKS] {
        run.fill(0);
        ok &= dev.read_run(start, &mut run[..len * BLOCK_SIZE]).is_ok();
        ok &= run[..len * BLOCK_SIZE]
            .iter()
            .enumerate()
            .all(|(k, &v)| v == pattern(k / BLOCK_SIZE, k % BLOCK_SIZE));
    }
    // ADR-302: other bytes written as one run, each block then read back alone.
    let fresh: alloc::vec::Vec<[u8; BLOCK_SIZE]> = (0..RUN_PROOF_BLOCKS)
        .map(|i| core::array::from_fn(|j| !pattern(i, j)))
        .collect();
    let refs: alloc::vec::Vec<&[u8; BLOCK_SIZE]> = fresh.iter().collect();
    ok &= dev.write_run(start, &refs).is_ok() && dev.flush().is_ok();
    for (i, p) in fresh.iter().enumerate() {
        let mut b = [0u8; BLOCK_SIZE];
        ok &= dev.read_block(start + i, &mut b).is_ok() && b == *p;
    }
    ok &= dev.write_run(last, &refs[..2]) == Err(StorageError::OutOfRange);
    check!(
        "ahci: a run of blocks reads and writes each block's own bytes (queued where HBA and disk have NCQ)",
        ok
    );
    let base = n;
    match crate::fs::selftest_on(&mut *dev, |i, p, name| log(base + i, p, name)) {
        Ok(c) => n += c,
        Err((i, name)) => return Err((base + i, name)),
    }
    Ok(n)
}

/// Blocks of the run invariants and of the boot's read timing.
pub const RUN_PROOF_BLOCKS: usize = 48;

/// Print one line of read timing per disk that queues (ADR-297), and one of write timing for the
/// scratch disk (ADR-302), which gets back the bytes it held. No time is gated.
pub fn log_read_times<H: VirtioHal, R: Regs>(disks: &[AhciDisk<H, R>], line: &mut dyn FnMut(&str)) {
    let mut out = alloc::vec![0u8; RUN_PROOF_BLOCKS * BLOCK_SIZE];
    for d in disks.iter().filter(|d| d.num_blocks() >= RUN_PROOF_BLOCKS) {
        if let Some((one, single, many)) = d.time_reads(0, &mut out) {
            line(&alloc::format!(
                "[ahci] port {} read {} blocks: {} us one command per block, {} us queued 1 in flight, {} us queued {} in flight",
                d.port_index(),
                RUN_PROOF_BLOCKS,
                one / 1000,
                single / 1000,
                many / 1000,
                d.depth
            ));
        }
        if let Some((one, single, many)) = d.time_writes(0, &mut out) {
            line(&alloc::format!(
                "[ahci] port {} wrote {} blocks: {} us one command per block, {} us queued 1 in flight, {} us queued {} in flight",
                d.port_index(),
                RUN_PROOF_BLOCKS,
                one / 1000,
                single / 1000,
                many / 1000,
                d.depth
            ));
        }
    }
}

/// Reads of sector 0 per disk in the measured interrupt run: enough that a missing acknowledgement
/// or a lost interrupt shows as a count mismatch, few enough to be invisible in the boot budget.
const RUN_READS_PER_DISK: u64 = 8;
/// The quiet window after the run, in nanoseconds of the platform clock (see `nvme`).
const QUIET_WINDOW_NS: u64 = 5_000_000;

/// The interrupt group (ADR-264): proves every disk's completions wake the CPU, reads only, so it
/// holds on any machine's disks. `first` is the number already proved; the return is how many this
/// group proved. `probe` reads the platform's interrupt counters (taking any pending interrupt
/// first). Each check fails if the path is reverted: spinning shows in the driver's polled count,
/// an unarmed HBA as no interrupt, an unacknowledged IS as the NEXT completion raising none, and a
/// lost wakeup as a sleep only the bounding timer ended.
pub fn interrupt_suite<H: VirtioHal, R: Regs, F: FnMut(usize, bool, &str)>(
    disks: &[AhciDisk<H, R>],
    first: usize,
    probe: IrqProbe,
    log: &mut F,
) -> Result<usize, (usize, &'static str)> {
    use crate::devirq::RunFault::{
        BoundWake, ExtraInterrupts, LostInterrupt, NeverSlept, NoInterrupt, SilentlyPolled,
    };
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
    // Total commands completed through the wait / by spinning, across every disk.
    let counts = || {
        disks.iter().fold((0u64, 0u64), |(s, p), d| {
            let (ds, dp) = d.completion_counts();
            (s + ds, p + dp)
        })
    };
    check!(
        "ahci: every disk's port interrupts are enabled and its commands wait through the platform",
        !disks.is_empty() && disks.iter().all(|d| d.waits_on_platform())
    );
    let commands = RUN_READS_PER_DISK * disks.len() as u64;
    let (slept0, polled0) = counts();
    let before = probe();
    let mut same = true;
    for d in disks {
        let mut base = [0u8; 512];
        same &= d.read_first_sector(&mut base).is_ok();
        for _ in 1..RUN_READS_PER_DISK {
            let mut back = [0u8; 512];
            same &= d.read_first_sector(&mut back).is_ok() && back == base;
        }
    }
    let after = probe();
    let (slept1, polled1) = counts();
    let run = judge_run(commands, slept1 - slept0, polled1 - polled0, before, after);
    verdict!(
        "ahci: every command of the run raised exactly one interrupt and none was polled (counted interrupts == completed commands)",
        run,
        |f| !matches!(f, SilentlyPolled | NoInterrupt | LostInterrupt | ExtraInterrupts)
    );
    check!("ahci: the run's sector data is intact on every disk", same);
    verdict!(
        "ahci: the CPU slept until the HBA answered, and no sleep needed the bounding timer",
        run,
        |_f| false
    );
    // Acknowledged: PxIS then IS were written 1-to-clear after each completion, so both read zero
    // now, and the NEXT completion still raises its interrupt (a stale IS would swallow it).
    let clear = disks.iter().all(|d| d.interrupt_status() == (0, 0));
    let (slept0, polled0) = counts();
    let before = probe();
    let mut next_ok = true;
    for d in disks {
        let mut s = [0u8; 512];
        next_ok &= d.read_first_sector(&mut s).is_ok();
    }
    let after = probe();
    let (slept1, polled1) = counts();
    let next = judge_run(
        disks.len() as u64,
        slept1 - slept0,
        polled1 - polled0,
        before,
        after,
    );
    // One command per disk: on a busy host the disk may answer before the CPU halts, or after the
    // bounding timer. The exact count of interrupts is the question here; the sleeps are above.
    check!(
        "ahci: PxIS then IS are acknowledged write-1-to-clear (both read clear) and the next completion still interrupts",
        clear && next_ok && matches!(next, Ok(()) | Err(BoundWake | NeverSlept))
    );
    // The lost-wakeup window on the first disk.
    let (slept0, polled0) = counts();
    let before = probe();
    let mut raced = [0u8; 512];
    let landed = disks[0].race_read_first_sector(&mut raced).is_ok();
    let after = probe();
    let (slept1, polled1) = counts();
    check!(
        "ahci: a completion that races the wait is not lost (its interrupt wakes the sleep at once, not the bounding timer)",
        landed && judge_run(1, slept1 - slept0, polled1 - polled0, before, after).is_ok()
    );
    // ADR-297: several commands in flight share interrupts, so no exact count here.
    let d = &disks[0];
    let blocks = RUN_PROOF_BLOCKS.min(d.num_blocks());
    let mut one = alloc::vec![0u8; blocks * BLOCK_SIZE];
    let mut ran = alloc::vec![0u8; blocks * BLOCK_SIZE];
    let mut same = true;
    for (i, blk) in one.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
        same &= d.read_block(i, blk).is_ok();
    }
    let (_, polled0) = counts();
    let before = probe();
    same &= d.read_run(0, &mut ran).is_ok() && ran == one;
    let after = probe();
    check!(
        "ahci: a run of blocks completes through the platform wait, none polled, acknowledged, same bytes as block by block",
        same && counts().1 == polled0
            && after.interrupts > before.interrupts
            && after.bound_wakes == before.bound_wakes
            && d.interrupt_status() == (0, 0)
    );
    let quiet_from = probe();
    let t0 = H::now_ns();
    while H::now_ns().wrapping_sub(t0) < QUIET_WINDOW_NS {
        core::hint::spin_loop();
    }
    check!(
        "ahci: nothing is left pending once the status is acknowledged (a quiet window takes no interrupt)",
        probe().interrupts == quiet_from.interrupts && disks.iter().all(|d| d.interrupt_status() == (0, 0))
    );
    Ok(n - first)
}

/// What stands in for the interrupt group when the platform could not arm the HBA's interrupt
/// (ADR-264): ONE invariant, and it passes only if the fallback is real, NAMED and counted - every
/// disk completed its commands by polling, none through a wait, and the reason is not empty. A
/// machine that falls back silently, or claims a reason while waiting on a wake that cannot come,
/// fails here. Returns the invariants proved (1).
pub fn fallback_suite<H: VirtioHal, R: Regs, F: FnMut(usize, bool, &str)>(
    disks: &[AhciDisk<H, R>],
    first: usize,
    reason: &str,
    log: &mut F,
) -> Result<usize, (usize, &'static str)> {
    const NAME: &str =
        "ahci: completions are polled for a named, counted reason (no interrupt path armed)";
    let mut s = [0u8; 512];
    let reads = disks.iter().all(|d| d.read_first_sector(&mut s).is_ok());
    let polled_only = disks.iter().all(|d| {
        let (slept, polled) = d.completion_counts();
        slept == 0 && polled > 0 && !d.waits_on_platform()
    });
    let ok = !reason.is_empty() && reads && polled_only;
    log(first + 1, ok, NAME);
    if ok {
        Ok(1)
    } else {
        Err((
            first + 1,
            "ahci: fallback to polling without a named reason or with a wait armed",
        ))
    }
}
