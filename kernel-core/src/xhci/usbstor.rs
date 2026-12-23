//! A USB storage stick as a block device (REQ-DRV-035, ADR-307): the USB Mass Storage Class
//! Bulk-Only Transport 1.0 ("BOT" below) carrying the SCSI commands a disk needs (SPC-4, SBC-3).
//!
//! A stick is untrusted and anyone may plug one in. This module reads and writes only what its
//! caller asks for: it never formats, mounts or boots from one, and it is looked at only by the
//! console's polling loop, never by the boot. Every word the device says is checked, every
//! operation has one deadline on the clock, and a stick that fails is reset or let go without
//! touching the keyboard or the mouse.

use super::*;
use crate::storage::{BlockDevice, StorageError, BLOCK_SIZE};
use core::cell::RefCell;

pub const TRB_RESET_ENDPOINT: u32 = 14;
pub const TRB_STOP_ENDPOINT: u32 = 15;
pub const TRB_SET_TR_DEQUEUE: u32 = 16;

const EP_TYPE_BULK_OUT: u32 = 2;
const EP_TYPE_BULK_IN: u32 = 6;
/// Endpoint states in an output context (xHCI 1.2 §6.2.3).
const EP_STATE_HALTED: u32 = 2;

/// Mass storage, SCSI transparent command set, Bulk-Only Transport.
const CLASS_STORAGE: [u8; 3] = [8, 6, 0x50];
/// SuperSpeed Endpoint Companion descriptor type (USB 3.2 §9.6.7).
const DESC_SS_COMPANION: u8 = 0x30;

/// Command Block Wrapper and Command Status Wrapper (BOT §5).
pub const CBW_LEN: usize = 31;
pub const CSW_LEN: usize = 13;
pub const CBW_SIGNATURE: u32 = 0x4342_5355;
pub const CSW_SIGNATURE: u32 = 0x5342_5355;
const CBW_FLAG_IN: u8 = 0x80;
/// Where the two wrappers sit in the device's buffer frame, past the control-transfer data.
const CBW_OFF: usize = CTRL_BUF;
const CSW_OFF: usize = CTRL_BUF + 64;
/// CSW status: passed, failed; anything else is a phase error.
const CSW_PASSED: u8 = 0;
const CSW_FAILED: u8 = 1;
/// The class request that resets the transport (BOT §3.1).
const REQ_BOT_RESET: u8 = 0xFF;
const FEATURE_ENDPOINT_HALT: u16 = 0;

pub const SCSI_TEST_UNIT_READY: u8 = 0x00;
pub const SCSI_REQUEST_SENSE: u8 = 0x03;
pub const SCSI_INQUIRY: u8 = 0x12;
pub const SCSI_READ_CAPACITY_10: u8 = 0x25;
pub const SCSI_READ_10: u8 = 0x28;
pub const SCSI_WRITE_10: u8 = 0x2A;
pub const SCSI_SYNCHRONIZE_CACHE_10: u8 = 0x35;
const INQUIRY_LEN: usize = 36;
const SENSE_LEN: usize = 18;
const CAPACITY_LEN: usize = 8;

/// How long everything said to a newly plugged stick may take, all of it together. The console
/// waits this long at worst.
pub const PROBE_BUDGET_NS: u64 = 5_000_000_000;
/// How long one read, write or flush may take, all its phases together.
pub const IO_BUDGET_NS: u64 = 4_000_000_000;
/// Times a new stick is asked whether it is ready (the first answer after a reset is normally
/// "unit attention"), and the wait between two.
const READY_TRIES: u32 = 8;
const READY_PAUSE_NS: u64 = 100_000_000;

/// Why a stick, or one command to it, was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StickError {
    /// No stick is held.
    Absent,
    /// The transfer itself: a timeout, an unplug, a completion code.
    Usb(XhciError),
    /// A Command Status Wrapper of the wrong length, signature, tag, status or residue.
    Status,
    /// The device moved fewer bytes than asked and called it success, or too few to read.
    Short,
    /// The device failed the command; the sense key says why.
    Failed(u8),
    /// The unit never became ready.
    NotReady,
    /// Not a direct-access block device.
    NotDisk,
    /// A block size other than 512 or 4096 bytes.
    BlockSize,
    /// No whole block, or more blocks than READ CAPACITY(10) can name.
    Capacity,
    /// The block is past the end of the stick.
    OutOfRange,
}

impl StickError {
    pub fn name(self) -> &'static str {
        match self {
            Self::Absent => "no USB disk",
            Self::Usb(XhciError::Timeout) => "the USB disk did not answer in time",
            Self::Usb(XhciError::Port) => "the USB disk was unplugged",
            Self::Usb(_) => "a USB transfer to the disk failed",
            Self::Status => "the USB disk sent a bad status",
            Self::Short => "the USB disk sent too little data",
            Self::Failed(_) => "the USB disk failed the command",
            Self::NotReady => "the USB disk is not ready",
            Self::NotDisk => "the USB device is not a disk",
            Self::BlockSize => "the USB disk's block size is neither 512 nor 4096",
            Self::Capacity => "the USB disk's capacity is unusable",
            Self::OutOfRange => "that block is past the end of the USB disk",
        }
    }
}

/// What a configuration descriptor says about its mass storage interface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StorageDesc {
    pub config_value: u8,
    pub interface: u8,
    /// Bulk-IN and bulk-OUT: endpoint address, maximum packet, maximum burst.
    pub ep_in: (u8, u16, u8),
    pub ep_out: (u8, u16, u8),
}

/// The first Bulk-Only SCSI interface with one bulk endpoint each way.
pub fn parse_mass_storage(cfg: &[u8]) -> Result<StorageDesc, XhciError> {
    if cfg.len() < 9 || cfg[1] != 2 {
        return Err(XhciError::Descriptor);
    }
    let (mut at, mut iface) = (0usize, None);
    let (mut ep_in, mut ep_out) = (None, None);
    // Which endpoint a companion descriptor right after it belongs to.
    let mut last: Option<bool> = None;
    while at < cfg.len() {
        let len = cfg[at] as usize;
        if len < 2 || at + len > cfg.len() {
            return Err(XhciError::Descriptor);
        }
        let d = &cfg[at..at + len];
        match d[1] {
            4 if len >= 9 => {
                if ep_in.is_some() && ep_out.is_some() {
                    break;
                }
                iface = (d[5..8] == CLASS_STORAGE && d[3] == 0).then_some(d[2]);
                (ep_in, ep_out, last) = (None, None, None);
            }
            5 if len >= 7 && iface.is_some() && d[3] & 0x3 == 2 => {
                let max_packet = u16::from_le_bytes([d[4], d[5]]) & 0x7FF;
                if max_packet == 0 || max_packet > 1024 || d[2] & 0x0F == 0 {
                    return Err(XhciError::Descriptor);
                }
                let is_in = d[2] & 0x80 != 0;
                let ep = if is_in { &mut ep_in } else { &mut ep_out };
                *ep = Some((d[2], max_packet, 0));
                last = Some(is_in);
            }
            DESC_SS_COMPANION if len >= 6 => {
                if let Some(is_in) = last.take() {
                    let ep = if is_in { &mut ep_in } else { &mut ep_out };
                    if let Some(ep) = ep {
                        ep.2 = d[2].min(15);
                    }
                }
            }
            _ => {}
        }
        at += len;
    }
    match (iface, ep_in, ep_out) {
        (Some(interface), Some(ep_in), Some(ep_out)) => Ok(StorageDesc {
            config_value: cfg[5],
            interface,
            ep_in,
            ep_out,
        }),
        _ => Err(XhciError::NotKeyboard),
    }
}

/// One held stick: its device (whose interrupt ring is the bulk-IN ring), the bulk-OUT ring, and
/// what it said it is.
#[derive(Debug)]
pub(super) struct Stick {
    pub(super) dev: UsbDevice,
    out: Ring,
    interface: u8,
    ep_in: u8,
    ep_out: u8,
    tag: u32,
    facts: StickFacts,
}

impl Stick {
    pub(super) fn at(&self) -> (u8, u8) {
        (self.dev.port, self.dev.hub_port)
    }

    /// The bulk endpoint of one direction: its address and device context index.
    fn endpoint(&self, is_in: bool) -> (u8, u8) {
        let ep = if is_in { self.ep_in } else { self.ep_out };
        (ep, (ep & 0x0F) * 2 + is_in as u8)
    }
}

/// What the held stick is. The names are the device's own words with everything but printable
/// ASCII replaced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StickFacts {
    pub vendor: [u8; 8],
    pub product: [u8; 16],
    /// Bytes in one of the device's blocks: 512 or 4096.
    pub block_bytes: u32,
    pub blocks: u64,
}

impl StickFacts {
    fn text(raw: &[u8]) -> &str {
        core::str::from_utf8(raw).unwrap_or("").trim()
    }
    pub fn vendor(&self) -> &str {
        Self::text(&self.vendor)
    }
    pub fn product(&self) -> &str {
        Self::text(&self.product)
    }
    pub fn bytes(&self) -> u64 {
        self.blocks * self.block_bytes as u64
    }
}

/// Data phase of one command: none, into the data frame, or out of it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Data {
    None,
    In(usize),
    Out(usize),
}

impl<H: VirtioHal, R: NvmeRegs> Xhci<H, R> {
    /// SET_CONFIGURATION and Configure Endpoint for the two bulk endpoints; the device moves to
    /// the stick's bank. Nothing is said to the disk yet.
    pub(super) unsafe fn setup_stick(
        &mut self,
        mut dev: UsbDevice,
        desc: StorageDesc,
    ) -> Result<Stick, XhciError> {
        self.control(&mut dev, 0x00, 9, desc.config_value as u16, 0, 0)?;
        let [out_frame, _] = self.bulk;
        write_bytes(out_frame as *mut u8, 0, crate::dma::PAGE);
        let out = Ring::new(out_frame);
        let dci_in = (desc.ep_in.0 & 0x0F) * 2 + 1;
        let dci_out = (desc.ep_out.0 & 0x0F) * 2;
        let icc = self.ctx(dev.ictx, 0);
        write_volatile(icc, 0);
        write_volatile(icc.add(1), 1 | 1 << dci_in | 1 << dci_out);
        let sc0 = self.ctx(dev.ictx, 1);
        let kept = read_volatile(sc0) & !(0x1F << SLOT_ENTRIES_SHIFT);
        write_volatile(
            sc0,
            kept | (dci_in.max(dci_out) as u32) << SLOT_ENTRIES_SHIFT,
        );
        for (dci, kind, (_, max_packet, burst), ring) in [
            (dci_in, EP_TYPE_BULK_IN, desc.ep_in, dev.intr),
            (dci_out, EP_TYPE_BULK_OUT, desc.ep_out, out),
        ] {
            let ep = self.ctx(dev.ictx, dci as usize + 1);
            write_volatile(ep, 0);
            write_volatile(
                ep.add(1),
                3 << 1 | kind << 3 | (burst as u32) << 8 | (max_packet as u32) << 16,
            );
            write_volatile(ep.add(2) as *mut u64, ring.dequeue());
            write_volatile(ep.add(4), crate::dma::PAGE as u32);
        }
        H::barrier();
        self.command(
            dev.ictx as u64,
            TRB_CONFIGURE_EP << 10 | (dev.slot as u32) << 24,
        )?;
        for dci in [dci_in, dci_out] {
            if read_volatile(self.ctx(dev.octx, dci as usize)) & 0x7 != EP_STATE_RUNNING {
                return Err(XhciError::State);
            }
        }
        self.release_bank(STICK)?;
        self.frames.swap(DEV, STICK);
        self.slot.swap(DEV, STICK);
        Ok(Stick {
            dev,
            out,
            interface: desc.interface,
            ep_in: desc.ep_in.0,
            ep_out: desc.ep_out.0,
            tag: 0,
            facts: StickFacts::default(),
        })
    }

    /// Give the next transfer or command only what is left until `deadline`.
    fn until(&mut self, deadline: u64) -> Result<(), StickError> {
        let left = deadline.saturating_sub(H::now_ns());
        if left == 0 {
            return Err(StickError::Usb(XhciError::Timeout));
        }
        self.budget_ns = left;
        Ok(())
    }

    /// One bulk transfer of `len` bytes at `buf`: the completion code and the bytes moved.
    fn bulk_transfer(
        &mut self,
        s: &mut Stick,
        is_in: bool,
        buf: usize,
        len: usize,
        deadline: u64,
    ) -> Result<(u8, usize), StickError> {
        self.until(deadline)?;
        if !self.dma.visible(buf, len) {
            return Err(StickError::Usb(XhciError::Memory));
        }
        let (_, dci) = s.endpoint(is_in);
        let ring = if is_in { &mut s.dev.intr } else { &mut s.out };
        // SAFETY: the ring frame belongs to this stick, and the buffer was checked above.
        let at =
            unsafe { ring.push::<H>(buf as u64, len as u32, TRB_NORMAL << 10 | TRB_IOC | TRB_ISP) };
        self.ring_doorbell(s.dev.slot, dci as u32);
        let ev = self.transfer_event(s.dev.slot).map_err(StickError::Usb)?;
        let residual = (ev.status & 0xFF_FFFF) as usize;
        if ev.param != at || (ev.control >> 16) & 0x1F != dci as u32 || residual > len {
            return Err(StickError::Usb(XhciError::Unexpected));
        }
        Ok((ev.code(), len - residual))
    }

    /// Stop (or, after a stall, reset) the host's side of one bulk endpoint (§4.6.8, §4.6.9), so
    /// nothing queued on it can complete later.
    fn quiesce(&mut self, s: &Stick, is_in: bool, deadline: u64) -> Result<(), StickError> {
        let (_, dci) = s.endpoint(is_in);
        let at = (s.dev.slot as u32) << 24 | (dci as u32) << 16;
        self.until(deadline)?;
        // SAFETY: the output context of an enabled slot.
        let state = unsafe { read_volatile(self.ctx(s.dev.octx, dci as usize)) & 0x7 };
        let kind = match state {
            EP_STATE_HALTED => TRB_RESET_ENDPOINT,
            EP_STATE_RUNNING => TRB_STOP_ENDPOINT,
            _ => return Ok(()),
        };
        // SAFETY: the controller is running.
        unsafe { self.command(0, kind << 10 | at) }.map_err(StickError::Usb)?;
        Ok(())
    }

    /// Bring one bulk endpoint back to an empty ring on both sides: quiesce it, clear the
    /// device's halt, and move the dequeue pointer past everything queued (§4.6.10).
    fn unwedge(&mut self, s: &mut Stick, is_in: bool, deadline: u64) -> Result<(), StickError> {
        self.quiesce(s, is_in, deadline)?;
        let (ep, dci) = s.endpoint(is_in);
        let at = (s.dev.slot as u32) << 24 | (dci as u32) << 16;
        self.until(deadline)?;
        // SAFETY: the stick is a device this controller addressed.
        unsafe {
            self.control(
                &mut s.dev,
                0x02,
                REQ_CLEAR_FEATURE,
                FEATURE_ENDPOINT_HALT,
                ep as u16,
                0,
            )
        }
        .map_err(StickError::Usb)?;
        let ring = if is_in { &s.dev.intr } else { &s.out };
        let next = (ring.base + ring.idx * TRB_BYTES) as u64 | ring.cycle as u64;
        self.until(deadline)?;
        // SAFETY: the controller is running; `next` is inside the stick's own ring.
        unsafe { self.command(next, TRB_SET_TR_DEQUEUE << 10 | at) }.map_err(StickError::Usb)?;
        Ok(())
    }

    /// Reset recovery (BOT §5.3.4). Both endpoints are quiesced first: a transfer still queued
    /// must not complete while the class request is waited for.
    fn reset_recovery(&mut self, s: &mut Stick, deadline: u64) -> Result<(), StickError> {
        self.quiesce(s, true, deadline)?;
        self.quiesce(s, false, deadline)?;
        self.until(deadline)?;
        // SAFETY: the stick is a device this controller addressed.
        unsafe { self.control(&mut s.dev, 0x21, REQ_BOT_RESET, 0, s.interface as u16, 0) }
            .map_err(StickError::Usb)?;
        self.unwedge(s, true, deadline)?;
        self.unwedge(s, false, deadline)
    }

    /// Command, data and status (BOT §5). Returns the bytes of data the device both moved and
    /// accounts for. A stalled phase is cleared as the specification says.
    fn transport(
        &mut self,
        s: &mut Stick,
        cdb: &[u8],
        data: Data,
        deadline: u64,
    ) -> Result<usize, StickError> {
        let (len, is_in) = match data {
            Data::None => (0, false),
            Data::In(n) => (n, true),
            Data::Out(n) => (n, false),
        };
        s.tag = s.tag.wrapping_add(1);
        let mut cbw = [0u8; CBW_LEN];
        cbw[0..4].copy_from_slice(&CBW_SIGNATURE.to_le_bytes());
        cbw[4..8].copy_from_slice(&s.tag.to_le_bytes());
        cbw[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        cbw[12] = if is_in { CBW_FLAG_IN } else { 0 };
        cbw[14] = cdb.len() as u8;
        cbw[15..15 + cdb.len()].copy_from_slice(cdb);
        let at = s.dev.buf + CBW_OFF;
        // SAFETY: inside the stick's own buffer frame.
        unsafe { core::ptr::copy_nonoverlapping(cbw.as_ptr(), at as *mut u8, CBW_LEN) };
        let (code, sent) = self.bulk_transfer(s, false, at, CBW_LEN, deadline)?;
        if code != CC_SUCCESS {
            return Err(StickError::Usb(XhciError::Transfer(code)));
        }
        if sent != CBW_LEN {
            return Err(StickError::Short);
        }
        let mut moved = 0;
        if len > 0 {
            let (code, n) = self.bulk_transfer(s, is_in, self.bulk[1], len, deadline)?;
            match code {
                CC_SUCCESS | CC_SHORT_PACKET => moved = n,
                CC_STALL => self.unwedge(s, is_in, deadline)?,
                c => return Err(StickError::Usb(XhciError::Transfer(c))),
            }
        }
        let at = s.dev.buf + CSW_OFF;
        // SAFETY: inside the stick's own buffer frame.
        unsafe { write_bytes(at as *mut u8, 0, CSW_LEN) };
        let (mut code, mut got) = self.bulk_transfer(s, true, at, CSW_LEN, deadline)?;
        if code == CC_STALL {
            self.unwedge(s, true, deadline)?;
            (code, got) = self.bulk_transfer(s, true, at, CSW_LEN, deadline)?;
        }
        if !matches!(code, CC_SUCCESS | CC_SHORT_PACKET) {
            return Err(StickError::Usb(XhciError::Transfer(code)));
        }
        let mut csw = [0u8; CSW_LEN];
        // SAFETY: as above, and the controller has finished with it.
        unsafe {
            for (i, b) in csw.iter_mut().enumerate() {
                *b = read_volatile((at + i) as *const u8);
            }
        }
        let word = |i: usize| u32::from_le_bytes([csw[i], csw[i + 1], csw[i + 2], csw[i + 3]]);
        let residue = word(8) as usize;
        if got != CSW_LEN
            || word(0) != CSW_SIGNATURE
            || word(4) != s.tag
            || csw[12] > CSW_FAILED
            || residue > len
        {
            return Err(StickError::Status);
        }
        if csw[12] == CSW_PASSED {
            Ok(moved.min(len - residue))
        } else {
            // The sense key is read by the caller.
            Err(StickError::Failed(0))
        }
    }

    /// One SCSI command. A failed command is asked why; anything wrong with the transport itself
    /// is followed by reset recovery, and `gone` is set when the stick cannot be brought back.
    fn scsi(
        &mut self,
        s: &mut Stick,
        cdb: &[u8],
        data: Data,
        deadline: u64,
        gone: &mut bool,
    ) -> Result<usize, StickError> {
        let mut r = self.transport(s, cdb, data, deadline);
        if r == Err(StickError::Failed(0)) {
            let sense = [SCSI_REQUEST_SENSE, 0, 0, 0, SENSE_LEN as u8, 0];
            r = match self.transport(s, &sense, Data::In(SENSE_LEN), deadline) {
                Ok(n) if n >= 3 => {
                    // SAFETY: the data frame, which the controller has finished with.
                    let key = unsafe { read_volatile((self.bulk[1] + 2) as *const u8) };
                    Err(StickError::Failed(key & 0x0F))
                }
                Ok(_) => Err(StickError::Short),
                Err(e) => Err(e),
            };
            if matches!(r, Err(StickError::Failed(_) | StickError::Short)) {
                return r;
            }
        }
        if r.is_err() {
            // Recovery has its own time: the command's may be what ran out.
            let again = H::now_ns().wrapping_add(BUDGET_NS);
            *gone = r == Err(StickError::Usb(XhciError::Port))
                || self.reset_recovery(s, again).is_err();
        }
        r
    }

    /// Ask a new stick what it is, within [`PROBE_BUDGET_NS`] in all.
    pub(super) fn probe_stick(&mut self, s: &mut Stick) -> Result<(), StickError> {
        let budget = self.budget_ns;
        let r = self.probe_within(s);
        self.budget_ns = budget;
        r
    }

    fn probe_within(&mut self, s: &mut Stick) -> Result<(), StickError> {
        self.enum_port = s.dev.port;
        let deadline = H::now_ns().wrapping_add(PROBE_BUDGET_NS);
        let mut gone = false;
        let cdb = [SCSI_INQUIRY, 0, 0, 0, INQUIRY_LEN as u8, 0];
        let n = self.scsi(s, &cdb, Data::In(INQUIRY_LEN), deadline, &mut gone)?;
        if n < INQUIRY_LEN {
            return Err(StickError::Short);
        }
        let data = self.bulk[1];
        // SAFETY: the data frame, which the controller has finished with.
        let byte = |i: usize| unsafe { read_volatile((data + i) as *const u8) };
        // Peripheral device type: direct access block device.
        if byte(0) & 0x1F != 0 {
            return Err(StickError::NotDisk);
        }
        let printable = |b: u8| if (b' '..=b'~').contains(&b) { b } else { b'?' };
        s.facts.vendor = core::array::from_fn(|i| printable(byte(8 + i)));
        s.facts.product = core::array::from_fn(|i| printable(byte(16 + i)));
        let mut tries = 0;
        loop {
            match self.scsi(
                s,
                &[SCSI_TEST_UNIT_READY, 0, 0, 0, 0, 0],
                Data::None,
                deadline,
                &mut gone,
            ) {
                Ok(_) => break,
                Err(StickError::Failed(_)) if tries + 1 < READY_TRIES => tries += 1,
                Err(StickError::Failed(_)) => return Err(StickError::NotReady),
                Err(e) => return Err(e),
            }
            pause::<H>(READY_PAUSE_NS);
        }
        let mut cdb = [0u8; 10];
        cdb[0] = SCSI_READ_CAPACITY_10;
        if self.scsi(s, &cdb, Data::In(CAPACITY_LEN), deadline, &mut gone)? < CAPACITY_LEN {
            return Err(StickError::Short);
        }
        let be = |i: usize| u32::from_be_bytes(core::array::from_fn(|k| byte(i + k)));
        let (last, bytes) = (be(0), be(4));
        if bytes != 512 && bytes != BLOCK_SIZE as u32 {
            return Err(StickError::BlockSize);
        }
        // All ones: the disk wants READ CAPACITY(16), which is not spoken here.
        let blocks = last as u64 + 1;
        if last == u32::MAX || blocks < (BLOCK_SIZE as u32 / bytes) as u64 {
            return Err(StickError::Capacity);
        }
        (s.facts.block_bytes, s.facts.blocks) = (bytes, blocks);
        Ok(())
    }

    /// READ(10) or WRITE(10) of the [`BLOCK_SIZE`] block `block`, through the data frame.
    fn move_block(
        &mut self,
        s: &mut Stick,
        opcode: u8,
        block: u64,
        deadline: u64,
        gone: &mut bool,
    ) -> Result<(), StickError> {
        let per = BLOCK_SIZE as u32 / s.facts.block_bytes;
        if block >= s.facts.blocks / per as u64 {
            return Err(StickError::OutOfRange);
        }
        // Below `blocks`, which fits 32 bits.
        let lba = (block * per as u64) as u32;
        let mut cdb = [0u8; 10];
        cdb[0] = opcode;
        cdb[2..6].copy_from_slice(&lba.to_be_bytes());
        cdb[7..9].copy_from_slice(&(per as u16).to_be_bytes());
        let data = if opcode == SCSI_READ_10 {
            // SAFETY: the data frame; nothing is in flight. A stale block must not pass for read.
            unsafe { write_bytes(self.bulk[1] as *mut u8, 0, BLOCK_SIZE) };
            Data::In(BLOCK_SIZE)
        } else {
            Data::Out(BLOCK_SIZE)
        };
        if self.scsi(s, &cdb, data, deadline, gone)? < BLOCK_SIZE {
            return Err(StickError::Short);
        }
        Ok(())
    }
}

impl<H: VirtioHal, R: NvmeRegs> KeyboardInput<H, R> {
    /// What the held stick is, if one is held.
    pub fn stick(&self) -> Option<StickFacts> {
        self.stick.as_ref().map(|s| s.facts)
    }

    /// What the console's `usbdisk` asks: the held stick, and the first `out.len()` bytes of
    /// `block` when one is named. Reads only.
    pub fn usb_disk(
        &mut self,
        block: Option<u64>,
        out: &mut [u8],
    ) -> Result<StickFacts, &'static str> {
        let facts = self.stick().ok_or(StickError::Absent.name())?;
        if let Some(block) = block {
            self.stick_read(block, out).map_err(StickError::name)?;
        }
        Ok(facts)
    }

    /// One operation on the held stick under [`IO_BUDGET_NS`]; a stick that cannot be brought
    /// back is let go.
    fn on_stick<T>(
        &mut self,
        op: impl FnOnce(&mut Xhci<H, R>, &mut Stick, u64, &mut bool) -> Result<T, StickError>,
    ) -> Result<T, StickError> {
        if self.failed.is_some() {
            return Err(StickError::Absent);
        }
        let s = self.stick.as_mut().ok_or(StickError::Absent)?;
        let budget = self.x.budget_ns;
        self.x.enum_port = s.dev.port;
        let deadline = H::now_ns().wrapping_add(IO_BUDGET_NS);
        let mut gone = false;
        let r = op(&mut self.x, s, deadline, &mut gone);
        self.x.budget_ns = budget;
        if gone {
            self.drop_stick();
        }
        r
    }

    /// The first `out.len()` bytes (at most one block) of the [`BLOCK_SIZE`] block `block`.
    pub fn stick_read(&mut self, block: u64, out: &mut [u8]) -> Result<(), StickError> {
        self.on_stick(|x, s, deadline, gone| {
            x.move_block(s, SCSI_READ_10, block, deadline, gone)?;
            for (i, b) in out.iter_mut().enumerate().take(BLOCK_SIZE) {
                // SAFETY: the data frame, which the controller has finished with.
                *b = unsafe { read_volatile((x.bulk[1] + i) as *const u8) };
            }
            Ok(())
        })
    }

    /// Write one whole block. No console verb and no kernel path calls this (ADR-307).
    pub fn stick_write(&mut self, block: u64, data: &[u8; BLOCK_SIZE]) -> Result<(), StickError> {
        self.on_stick(|x, s, deadline, gone| {
            // SAFETY: the data frame; nothing is in flight.
            unsafe {
                core::ptr::copy_nonoverlapping(data.as_ptr(), x.bulk[1] as *mut u8, BLOCK_SIZE)
            };
            x.move_block(s, SCSI_WRITE_10, block, deadline, gone)
        })
    }

    /// SYNCHRONIZE CACHE(10) of the whole disk. A stick that refuses the command has not
    /// promised anything, so that is an error.
    pub fn stick_flush(&mut self) -> Result<(), StickError> {
        let mut cdb = [0u8; 10];
        cdb[0] = SCSI_SYNCHRONIZE_CACHE_10;
        self.on_stick(|x, s, deadline, gone| {
            x.scsi(s, &cdb, Data::None, deadline, gone).map(|_| ())
        })
    }

    /// Let the stick go and disable its slot, which ends whatever it still had queued.
    pub(super) fn drop_stick(&mut self) -> Option<(u8, u8)> {
        let (port, hub_port) = self.stick.take()?.at();
        if let Err(e) = self.x.release_bank(STICK) {
            self.fail(e);
            return None;
        }
        self.note(UsbNotice::StickDetached { port, hub_port });
        Some((port, hub_port))
    }
}

/// The held stick as a [`BlockDevice`].
pub struct StickBlocks<'a, H: VirtioHal, R: NvmeRegs>(RefCell<&'a mut KeyboardInput<H, R>>);

impl<'a, H: VirtioHal, R: NvmeRegs> StickBlocks<'a, H, R> {
    pub fn new(input: &'a mut KeyboardInput<H, R>) -> Self {
        StickBlocks(RefCell::new(input))
    }
}

fn storage(e: StickError) -> StorageError {
    match e {
        StickError::OutOfRange => StorageError::OutOfRange,
        _ => StorageError::Device,
    }
}

impl<H: VirtioHal, R: NvmeRegs> BlockDevice for StickBlocks<'_, H, R> {
    fn num_blocks(&self) -> usize {
        let facts = self.0.borrow().stick();
        facts.map_or(0, |f| (f.bytes() / BLOCK_SIZE as u64) as usize)
    }
    fn read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        if buf.len() != BLOCK_SIZE {
            return Err(StorageError::BadBlockSize);
        }
        self.0
            .borrow_mut()
            .stick_read(idx as u64, buf)
            .map_err(storage)
    }
    fn write_block(&mut self, idx: usize, buf: &[u8]) -> Result<(), StorageError> {
        let buf = buf.try_into().map_err(|_| StorageError::BadBlockSize)?;
        self.0
            .get_mut()
            .stick_write(idx as u64, buf)
            .map_err(storage)
    }
    fn flush(&mut self) -> Result<(), StorageError> {
        self.0.get_mut().stick_flush().map_err(storage)
    }
}
