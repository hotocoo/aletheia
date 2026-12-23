//! xHCI USB host controller driver (REQ-DRV-012, ADR-253): the first USB driver, so a machine whose
//! only keyboard is on USB has one. First rung: bring the controller up, reset a connected root
//! port, enable a slot, address the device, read its descriptors, and configure the interrupt-IN
//! endpoint of a HID keyboard in boot protocol. Everything is POLLED against a time budget, as the
//! NVMe and AHCI drivers are (ADR-223, ADR-225).
//!
//! Register offsets, bit positions, TRB layouts and context layouts follow the eXtensible Host
//! Controller Interface specification, revision 1.2 (section named per constant); USB requests and
//! descriptors follow USB 2.0 chapter 9 and the HID 1.11 boot protocol (appendix B). One hub tier
//! is driven (USB 2.0 chapter 11, ADR-298). A HID boot mouse is held beside the keyboard (ADR-306).
//! So is one USB storage stick, over bulk endpoints (ADR-307, [`usbstor`]).
//! The VM gates
//! drive QEMU's `qemu-xhci` with a `usb-kbd` attached.
//!
//! The driver is generic over [`NvmeRegs`] (32/64-bit register access to a BAR; the same seam the
//! NVMe driver uses) and [`VirtioHal`] (frames, barrier, clock), so the hosted tests drive the
//! IDENTICAL code against a simulated controller that can be told to misbehave.
//!
//! Fail-closed rules: a controller whose registers fall outside the mapped window, that never
//! leaves reset, does not run 4 KiB pages, asks for more scratchpad pages than this driver
//! provides, or reports a host-system or controller error is refused at init. Every command
//! completion must name the command TRB it answers and carry Success; every transfer event must
//! name a TRB of the transfer in flight and the slot it belongs to; a descriptor that does not
//! parse is an error, never a guess. Every address handed to the controller is a registered DMA
//! region (REQ-DRV-006).

use alloc::vec::Vec;
use core::marker::PhantomData;
use core::ptr::{read_volatile, write_bytes, write_volatile};

use crate::dma::DmaRegistry;
use crate::keymap::Keys;
use crate::nvme::NvmeRegs;
use crate::vinput::{
    KeyDecoder, RawEvent, BTN_LEFT, BTN_RIGHT, EV_KEY, EV_REL, EV_SYN, REL_X, REL_Y,
};
use crate::virtioblk::VirtioHal;
use alloc::collections::VecDeque;

mod usbstor;
use usbstor::Stick;
pub use usbstor::*;

/// PCI class code of an xHCI controller: serial bus (0Ch), USB (03h), xHCI programming interface
/// (30h).
pub const CLASS_XHCI: u32 = 0x0C_03_30;
/// Bytes of BAR0 the caller maps. Every register the driver touches must lie inside it; QEMU's
/// controller is exactly this size, and real controllers place the operational, runtime and
/// doorbell registers in the first 16 KiB.
pub const MAP_LEN: usize = 0x4000;

// --- Capability registers (§5.3) ----------------------------------------------------------------
/// CAPLENGTH (bits 7:0) and HCIVERSION (bits 31:16).
pub const CAP_CAPLENGTH: usize = 0x00;
/// HCSPARAMS1: MaxSlots 7:0, MaxIntrs 18:8, MaxPorts 31:24.
pub const CAP_HCSPARAMS1: usize = 0x04;
/// HCSPARAMS2: Max Scratchpad Buffers Hi 25:21, Lo 31:27.
pub const CAP_HCSPARAMS2: usize = 0x08;
/// HCCPARAMS1: AC64 bit 0, CSZ bit 2.
pub const CAP_HCCPARAMS1: usize = 0x10;
/// Doorbell array offset (bits 31:2).
pub const CAP_DBOFF: usize = 0x14;
/// Runtime register space offset (bits 31:5).
pub const CAP_RTSOFF: usize = 0x18;

// --- Operational registers (§5.4), from CAPLENGTH -----------------------------------------------
pub const OP_USBCMD: usize = 0x00;
pub const OP_USBSTS: usize = 0x04;
pub const OP_PAGESIZE: usize = 0x08;
pub const OP_CRCR: usize = 0x18;
pub const OP_DCBAAP: usize = 0x30;
pub const OP_CONFIG: usize = 0x38;
/// PORTSC of port 1; port `n` at `OP_PORTSC + 0x10 * (n - 1)` (§5.4.8).
pub const OP_PORTSC: usize = 0x400;

const USBCMD_RUN: u32 = 1 << 0;
const USBCMD_HCRST: u32 = 1 << 1;
const USBSTS_HCH: u32 = 1 << 0;
const USBSTS_HSE: u32 = 1 << 2;
const USBSTS_CNR: u32 = 1 << 11;
const USBSTS_HCE: u32 = 1 << 12;

pub const PORTSC_CCS: u32 = 1 << 0;
pub const PORTSC_PED: u32 = 1 << 1;
pub const PORTSC_PR: u32 = 1 << 4;
pub const PORTSC_PP: u32 = 1 << 9;
pub const PORTSC_PRC: u32 = 1 << 21;
/// Connect Status Change: something was plugged in or pulled out since the bit was last cleared.
pub const PORTSC_CSC: u32 = 1 << 17;
/// The RW1C change bits CSC..CEC (17..23): written back as ones to clear them.
pub const PORTSC_CHANGES: u32 = 0x7F << 17;
const PORTSC_SPEED_SHIFT: u32 = 10;

// --- Runtime registers (§5.5), from RTSOFF: interrupter 0 -----------------------------------------
pub const RT_IR0: usize = 0x20;
pub const IR_IMAN: usize = 0x00;
pub const IR_ERSTSZ: usize = 0x08;
pub const IR_ERSTBA: usize = 0x10;
pub const IR_ERDP: usize = 0x18;
const ERDP_EHB: u64 = 1 << 3;

// --- TRBs (§6.4) ---------------------------------------------------------------------------------
const TRB_BYTES: usize = 16;
/// TRBs in a command or transfer ring frame; the last slot is reserved for the Link TRB.
const RING_TRBS: usize = crate::dma::PAGE / TRB_BYTES;
/// TRBs in the event ring segment (the ERST entry sits in the same frame after it).
pub const EVENT_TRBS: usize = 128;
const ERST_OFF: usize = EVENT_TRBS * TRB_BYTES;

const TRB_CYCLE: u32 = 1 << 0;
const TRB_TC: u32 = 1 << 1;
const TRB_ISP: u32 = 1 << 2;
const TRB_IOC: u32 = 1 << 5;
const TRB_IDT: u32 = 1 << 6;
const TRB_DIR_IN: u32 = 1 << 16;

pub const TRB_NORMAL: u32 = 1;
pub const TRB_SETUP: u32 = 2;
pub const TRB_DATA: u32 = 3;
pub const TRB_STATUS: u32 = 4;
pub const TRB_LINK: u32 = 6;
pub const TRB_ENABLE_SLOT: u32 = 9;
pub const TRB_DISABLE_SLOT: u32 = 10;
pub const TRB_ADDRESS_DEVICE: u32 = 11;
pub const TRB_CONFIGURE_EP: u32 = 12;
pub const TRB_EVALUATE_CTX: u32 = 13;
pub const TRB_TRANSFER_EVENT: u32 = 32;
pub const TRB_COMMAND_COMPLETION: u32 = 33;
pub const TRB_PORT_STATUS_CHANGE: u32 = 34;

/// CRCR Command Abort (§5.4.5).
const CRCR_CA: u32 = 1 << 2;
/// CRCR Command Ring Running.
const CRCR_CRR: u32 = 1 << 3;

/// Completion codes (§6.4.5).
pub const CC_SUCCESS: u8 = 1;
pub const CC_STALL: u8 = 6;
pub const CC_SHORT_PACKET: u8 = 13;
pub const CC_COMMAND_RING_STOPPED: u8 = 24;

// --- Contexts (§6.2) -----------------------------------------------------------------------------
const SLOT_STATE_ADDRESSED: u32 = 2;
const EP_STATE_RUNNING: u32 = 1;
const EP_TYPE_CONTROL: u32 = 4;
const EP_TYPE_INTERRUPT_IN: u32 = 7;
/// Slot Context dword 0 (§6.2.2): Route String, Speed, Hub and Context Entries.
const SLOT_ROUTE_SPEED_SHIFT: u32 = 20;
const SLOT_HUB: u32 = 1 << 26;
const SLOT_ENTRIES_SHIFT: u32 = 27;
/// Slot Context dword 1: Root Hub Port Number, and a hub's Number of Ports.
const SLOT_ROOT_PORT_SHIFT: u32 = 16;
const SLOT_PORTS_SHIFT: u32 = 24;
/// Slot Context dword 2: TT Hub Slot ID (bits 7:0), TT Port Number (15:8), TT Think Time (17:16).
const SLOT_TT_PORT_SHIFT: u32 = 8;
const SLOT_TTT_SHIFT: u32 = 16;

// --- Hubs (USB 2.0 chapter 11) -------------------------------------------------------------------
/// bDeviceClass and bInterfaceClass of a hub (§11.23.1).
const CLASS_HUB: u8 = 9;
/// A route string names a downstream port in four bits (USB 3.2 §8.9), so a hub with more ports
/// than this is refused.
pub const HUB_MAX_PORTS: u8 = 15;
/// Class requests (§11.24.2): bmRequestType for the hub and for one of its ports, and bRequest.
const RT_HUB_IN: u8 = 0xA0;
const RT_HUB_OUT: u8 = 0x20;
const RT_PORT_IN: u8 = 0xA3;
const RT_PORT_OUT: u8 = 0x23;
const REQ_GET_STATUS: u8 = 0;
const REQ_CLEAR_FEATURE: u8 = 1;
const REQ_SET_FEATURE: u8 = 3;
const REQ_GET_DESCRIPTOR: u8 = 6;
/// Hub descriptor type (§11.23.2.1), its fixed bytes, and the most one of 255 ports would be.
const DESC_HUB: u8 = 0x29;
const HUB_DESC_MIN: usize = 7;
const HUB_DESC_MAX: u16 = 71;
/// Port feature selectors (table 11-17).
pub const PORT_RESET: u16 = 4;
pub const PORT_POWER: u16 = 8;
/// C_PORT_CONNECTION: the first change selector; `wPortChange` bit `n` is cleared by `16 + n`.
pub const C_PORT_CONNECTION: u16 = 16;
/// Change bits of `wPortChange`: connection, enable, suspend, over-current, reset.
const PORT_CHANGE_BITS: u16 = 5;
/// Hub change bits (local power, over-current) and their selectors, which equal the bit numbers.
const HUB_CHANGE_BITS: u16 = 2;
/// `wPortStatus` bits (table 11-21).
const HUB_PORT_CONNECTION: u16 = 1 << 0;
const HUB_PORT_ENABLE: u16 = 1 << 1;
const HUB_PORT_LOW_SPEED: u16 = 1 << 9;
const HUB_PORT_HIGH_SPEED: u16 = 1 << 10;
/// `wPortChange` bits.
const HUB_C_CONNECTION: u16 = 1 << 0;
const HUB_C_RESET: u16 = 1 << 4;
/// Reset recovery a device behind a hub port is given (§7.1.7.5, TRSTRCY).
pub const RESET_RECOVERY_NS: u64 = 10_000_000;

/// Scratchpad pages this driver will provide. A controller asking for more is refused by name.
pub const MAX_SCRATCHPADS: usize = 64;
/// Device slots this driver enables (CONFIG.MaxSlotsEn); a first rung binds one device.
const SLOTS_WANT: u32 = 8;
/// Bytes of the per-device buffer that carry control-transfer data; the report follows.
const CTRL_BUF: usize = 2048;
const REPORT_OFF: usize = CTRL_BUF;
/// A HID boot keyboard report: modifiers, reserved, six usages.
pub const REPORT_BYTES: usize = 8;

/// The bytes every HID boot mouse report starts with: buttons, X movement, Y movement
/// (HID 1.11 appendix B.2). A device may send more (a wheel), which is not read.
pub const MOUSE_REPORT_MIN: usize = 3;
/// Button bits of a boot mouse report and the evdev codes they are.
const MOUSE_BUTTONS: [(u8, u16); 2] = [(1 << 0, BTN_LEFT), (1 << 1, BTN_RIGHT)];
/// HID boot interface protocols (HID 1.11 §4.3).
const PROTOCOL_KEYBOARD: u8 = 1;
const PROTOCOL_MOUSE: u8 = 2;

/// Time budget for one command or control transfer, and for each reset/run wait.
pub const BUDGET_NS: u64 = 2_000_000_000;
/// Time budget for one command or request while the boot looks for a keyboard: what USB 2.0
/// §9.2.6.4 gives a request's first data. A slower device is picked up by the console's polling.
pub const BOOT_REQUEST_BUDGET_NS: u64 = 500_000_000;
/// Time the whole boot search may take, all devices together (ADR-331): no device, however many
/// there are or whatever they answer, holds the boot longer. What is not reached is left to the
/// console's polling.
pub const BOOT_SEARCH_BUDGET_NS: u64 = 5_000_000_000;
/// How long a port must be quiet before the device on it is enumerated: the connect debounce
/// interval of USB 2.0 §7.1.7.3 (TATTDB). A port that never settles is never enumerated.
pub const DEBOUNCE_NS: u64 = 100_000_000;

/// Why the controller or a device was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XhciError {
    /// No completion, or the controller did not change state, within the budget.
    Timeout,
    /// Capability registers that cannot describe a working controller.
    Capabilities,
    /// A register the capabilities place lies outside the mapped window.
    Window,
    /// The controller does not run 4 KiB pages.
    PageSize,
    /// More scratchpad pages requested than [`MAX_SCRATCHPADS`].
    Scratchpads,
    /// Host System Error or Host Controller Error after run.
    ControllerError,
    /// No frame, or a frame the DMA gate refused.
    Memory,
    /// A structure above 4 GiB on a controller without 64-bit addressing.
    Addressing,
    /// The port has nothing connected, or did not come out of reset enabled.
    Port,
    /// A command completed with this completion code.
    Command(u8),
    /// A transfer completed with this completion code.
    Transfer(u8),
    /// An event named a TRB, slot or type other than the one being waited for.
    Unexpected,
    /// A descriptor that does not parse, or is not what was asked for.
    Descriptor,
    /// The device has no HID boot interface that is wanted (a keyboard, or a mouse while none is
    /// held) with an interrupt-IN endpoint.
    NotKeyboard,
    /// The output context does not show the state the command promised.
    State,
    /// A hub behind a hub: only one tier is driven.
    HubTier,
    /// Another hub is already held: only one is driven.
    SecondHub,
    /// A hub the driver does not drive: SuperSpeed, or no port or more than [`HUB_MAX_PORTS`].
    UnsupportedHub,
}

/// What init observed, for the caller's log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XhciReport {
    pub version: u16,
    pub max_slots: u8,
    pub max_ports: u8,
    pub context_bytes: usize,
    pub scratchpads: usize,
}

/// One raw TRB as read from the event ring.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trb {
    pub param: u64,
    pub status: u32,
    pub control: u32,
}

impl Trb {
    pub fn kind(&self) -> u32 {
        (self.control >> 10) & 0x3F
    }
    pub fn code(&self) -> u8 {
        (self.status >> 24) as u8
    }
    pub fn slot(&self) -> u8 {
        (self.control >> 24) as u8
    }
}

/// A producer ring (command or transfer): one frame, the last TRB its Link back to the start.
#[derive(Clone, Copy, Debug)]
struct Ring {
    base: usize,
    idx: usize,
    cycle: bool,
}

impl Ring {
    fn new(base: usize) -> Self {
        Ring {
            base,
            idx: 0,
            cycle: true,
        }
    }

    /// Write one TRB at the enqueue point and return its address. The cycle bit is written last,
    /// after a barrier, so the controller never sees a half-written TRB as its own.
    unsafe fn push<H: VirtioHal>(&mut self, param: u64, status: u32, control: u32) -> u64 {
        if self.idx == RING_TRBS - 1 {
            let link = self.base + self.idx * TRB_BYTES;
            write_volatile(link as *mut u64, self.base as u64);
            write_volatile((link + 8) as *mut u32, 0);
            H::barrier();
            write_volatile(
                (link + 12) as *mut u32,
                TRB_LINK << 10 | TRB_TC | self.cycle as u32,
            );
            self.cycle = !self.cycle;
            self.idx = 0;
        }
        let t = self.base + self.idx * TRB_BYTES;
        write_volatile(t as *mut u64, param);
        write_volatile((t + 8) as *mut u32, status);
        H::barrier();
        write_volatile((t + 12) as *mut u32, control | self.cycle as u32);
        H::barrier();
        self.idx += 1;
        t as u64
    }

    /// The dequeue pointer to give the controller for this ring: base plus the cycle state.
    fn dequeue(&self) -> u64 {
        self.base as u64 | self.cycle as u64
    }
}

/// One addressed USB device: its slot, where it hangs, and the frames that belong to it.
#[derive(Debug)]
pub struct UsbDevice {
    pub slot: u8,
    /// The root port it is reached through.
    pub port: u8,
    /// The port of the held hub it is on, or 0 when it is on the root port itself.
    pub hub_port: u8,
    pub speed: u8,
    pub max_packet0: u16,
    ictx: usize,
    octx: usize,
    ep0: Ring,
    intr: Ring,
    buf: usize,
}

/// What a configuration descriptor says about its HID boot keyboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootKeyboardDesc {
    pub config_value: u8,
    pub interface: u8,
    pub endpoint: u8,
    pub max_packet: u16,
    pub interval: u8,
}

/// Which step of [`Xhci::bind_keyboard`] refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindStage {
    /// Port reset, Enable Slot or Address Device.
    Address,
    /// Device or configuration descriptor.
    Describe,
    /// SET_CONFIGURATION, SET_PROTOCOL or Configure Endpoint.
    Configure,
}

/// A configured boot keyboard, or boot mouse (`mouse`): the device, its endpoint's context index, and the TRB in flight.
#[derive(Debug)]
pub struct Keyboard {
    pub dev: UsbDevice,
    pub desc: BootKeyboardDesc,
    pub dci: u8,
    pub mouse: bool,
    pending: u64,
}

impl Keyboard {
    /// The bytes one interrupt transfer asks for. A mouse is asked for one packet: asking for more
    /// would let a second report complete the first transfer.
    fn transfer_len(&self) -> usize {
        if self.mouse {
            (self.desc.max_packet as usize).min(crate::dma::PAGE - REPORT_OFF)
        } else {
            REPORT_BYTES
        }
    }

    fn bank(&self) -> usize {
        bank_of(self.mouse)
    }

    fn at(&self) -> (u8, u8) {
        (self.dev.port, self.dev.hub_port)
    }
}

fn bank_of(mouse: bool) -> usize {
    if mouse {
        MOUSE
    } else {
        KBD
    }
}

/// The one hub held: its device, its status-change endpoint and what its ports last showed.
#[derive(Debug)]
struct Hub {
    dev: UsbDevice,
    ports: u8,
    dci: u8,
    /// The status-change transfer in flight, or 0.
    pending: u64,
    /// The hub reported a change and its ports have not been read since.
    rescan: bool,
    /// Ports with a device, one bit per port number, as last read.
    connected: u16,
    /// Per port: when it last changed, or 0 once dealt with.
    settle: [u64; HUB_MAX_PORTS as usize],
}

impl Hub {
    fn settle_connected(&mut self, except: u8, now: u64) {
        for p in 1..=self.ports {
            if p != except && self.connected & 1 << p != 0 {
                self.settle[p as usize - 1] = now;
            }
        }
    }
}

/// Frame and slot banks: the device being enumerated, the hub, the keyboard, the mouse and the
/// stick. A
/// device that is kept swaps its bank out of [`DEV`], which leaves a free one to enumerate in.
const DEV: usize = 0;
const HUB: usize = 1;
const KBD: usize = 2;
const MOUSE: usize = 3;
const STICK: usize = 4;
const BANKS: usize = 5;

/// A live xHCI controller.
pub struct Xhci<H: VirtioHal, R: NvmeRegs> {
    regs: R,
    op: usize,
    rt: usize,
    db: usize,
    csz: usize,
    ac64: bool,
    max_ports: u8,
    slots_en: u8,
    dcbaa: usize,
    cmd: Ring,
    evt: usize,
    evt_idx: usize,
    evt_cycle: bool,
    dma: DmaRegistry,
    budget_ns: u64,
    /// The clock time every wait ends at, whatever its own budget; `u64::MAX` outside the boot
    /// search.
    until_ns: u64,
    port_events: u64,
    /// A Port Status Change event was seen and the ports have not been read since.
    rescan: bool,
    /// The one device's input context, output context, EP0 ring, interrupt ring and buffer,
    /// allocated at bring-up so a later attach needs no new frame and no wider IOMMU grant.
    /// One such set per bank.
    frames: [[usize; 5]; BANKS],
    /// The stick's two frames beside its bank: the bulk-OUT ring and one block of data.
    bulk: [usize; 2],
    /// The device slot that is enabled, or 0.
    /// One per bank.
    slot: [u8; BANKS],
    hub: Option<Hub>,
    /// The devices the boot search let go, for the operator: the first few.
    passed: [Option<UsbNotice>; NOTICES],
    /// Root ports whose device said it is a hub. A keyboard leaving does not send us to them: a
    /// spare hub would take the place of the one the keyboard was behind.
    hubs_seen: [bool; 256],
    /// Per bank: the slot and endpoint of its interrupt transfer, and its completion when that
    /// arrived while something else was being waited for. One transfer is in flight per endpoint.
    watch: [(u8, u8); BANKS],
    held: [Option<Trb>; BANKS],
    /// The root port last addressed, so a wait on its transfers ends when it is unplugged.
    enum_port: u8,
    _hal: PhantomData<H>,
}

/// One zeroed frame, registered with the gate under `owner`.
fn frame<H: VirtioHal>(dma: &mut DmaRegistry, owner: &'static str) -> Result<usize, XhciError> {
    let f = H::alloc_frame().ok_or(XhciError::Memory)?;
    // SAFETY: a frame the HAL handed us exclusively, identity-mapped.
    unsafe { write_bytes(f as *mut u8, 0, crate::dma::PAGE) };
    dma.register(f, crate::dma::PAGE, owner)
        .map_err(|_| XhciError::Memory)?;
    Ok(f)
}

impl<H: VirtioHal, R: NvmeRegs> Xhci<H, R> {
    /// Bring the controller from whatever state firmware left it in to running, with a command
    /// ring, one event ring segment, the device context base array and any scratchpad pages.
    /// `window` is how many bytes of BAR0 the caller mapped.
    ///
    /// # Safety
    /// `regs` must reach an xHCI controller's BAR0, mapped for `window` bytes, that this kernel
    /// owns; `H::alloc_frame` must return identity-mapped frames the caller owns exclusively.
    pub unsafe fn init(regs: R, window: usize) -> Result<(Self, XhciReport), XhciError> {
        let cap0 = regs.r32(CAP_CAPLENGTH);
        let caplen = (cap0 & 0xFF) as usize;
        let version = (cap0 >> 16) as u16;
        let hcs1 = regs.r32(CAP_HCSPARAMS1);
        let hcs2 = regs.r32(CAP_HCSPARAMS2);
        let hcc1 = regs.r32(CAP_HCCPARAMS1);
        let db = (regs.r32(CAP_DBOFF) & !0x3) as usize;
        let rt = (regs.r32(CAP_RTSOFF) & !0x1F) as usize;
        let max_slots = (hcs1 & 0xFF) as u8;
        let max_intrs = (hcs1 >> 8) & 0x7FF;
        let max_ports = (hcs1 >> 24) as u8;
        if caplen < 0x20 || max_slots == 0 || max_intrs == 0 || max_ports == 0 {
            return Err(XhciError::Capabilities);
        }
        let op = caplen;
        if op + OP_PORTSC + 0x10 * max_ports as usize > window
            || rt + RT_IR0 + 0x20 > window
            || db + 4 * (max_slots as usize + 1) > window
        {
            return Err(XhciError::Window);
        }
        let scratchpads = ((((hcs2 >> 21) & 0x1F) << 5) | ((hcs2 >> 27) & 0x1F)) as usize;
        if scratchpads > MAX_SCRATCHPADS {
            return Err(XhciError::Scratchpads);
        }
        let csz = if hcc1 & (1 << 2) != 0 { 64 } else { 32 };
        let ac64 = hcc1 & 1 != 0;
        let slots_en = core::cmp::min(max_slots as u32, SLOTS_WANT) as u8;

        let mut x = Xhci {
            regs,
            op,
            rt,
            db,
            csz,
            ac64,
            max_ports,
            slots_en,
            dcbaa: 0,
            cmd: Ring::new(0),
            evt: 0,
            evt_idx: 0,
            evt_cycle: true,
            dma: DmaRegistry::new(),
            budget_ns: BUDGET_NS,
            until_ns: u64::MAX,
            port_events: 0,
            rescan: false,
            frames: [[0; 5]; BANKS],
            bulk: [0; 2],
            slot: [0; BANKS],
            hub: None,
            passed: [None; NOTICES],
            hubs_seen: [false; 256],
            watch: [(0, 0); BANKS],
            held: [None; BANKS],
            enum_port: 0,
            _hal: PhantomData,
        };

        // Stop, then reset (§4.2): a controller firmware left running must halt before HCRST.
        x.opw(OP_USBCMD, x.opr(OP_USBCMD) & !USBCMD_RUN);
        x.wait_op(OP_USBSTS, USBSTS_HCH, USBSTS_HCH)?;
        x.opw(OP_USBCMD, USBCMD_HCRST);
        x.wait_op(OP_USBCMD, USBCMD_HCRST, 0)?;
        x.wait_op(OP_USBSTS, USBSTS_CNR, 0)?;
        if x.opr(OP_PAGESIZE) & 1 == 0 {
            return Err(XhciError::PageSize);
        }

        // The DCBAA and the scratchpad array share one frame: 256 slots of 8 bytes, then up to
        // 256 scratchpad pointers.
        x.dcbaa = frame::<H>(&mut x.dma, "xhci.dcbaa")?;
        if scratchpads > 0 {
            let array = x.dcbaa + 2048;
            for i in 0..scratchpads {
                let page = frame::<H>(&mut x.dma, "xhci.scratchpad")?;
                x.check_addr(page)?;
                write_volatile((array + 8 * i) as *mut u64, page as u64);
            }
            write_volatile(x.dcbaa as *mut u64, array as u64);
        }
        x.cmd = Ring::new(frame::<H>(&mut x.dma, "xhci.cmd")?);
        x.evt = frame::<H>(&mut x.dma, "xhci.event")?;
        let owners = [
            "xhci.input",
            "xhci.device",
            "xhci.ep0",
            "xhci.intr",
            "xhci.buf",
        ];
        for bank in 0..BANKS {
            for (i, owner) in owners.into_iter().enumerate() {
                x.frames[bank][i] = frame::<H>(&mut x.dma, owner)?;
            }
        }
        x.bulk = [
            frame::<H>(&mut x.dma, "xhci.bulk")?,
            frame::<H>(&mut x.dma, "xhci.block")?,
        ];
        let banks = x.frames.into_iter().flatten().chain(x.bulk);
        for a in [x.dcbaa, x.cmd.base, x.evt].into_iter().chain(banks) {
            x.check_addr(a)?;
        }

        let config = x.opr(OP_CONFIG) & !0xFF;
        x.opw(OP_CONFIG, config | slots_en as u32);
        x.regs.w64(x.op + OP_DCBAAP, x.dcbaa as u64);
        x.regs.w64(x.op + OP_CRCR, x.cmd.dequeue());

        // Event ring: one segment, its ERST entry after it in the same frame (§4.9.4, §6.5).
        let erst = x.evt + ERST_OFF;
        write_volatile(erst as *mut u64, x.evt as u64);
        write_volatile((erst + 8) as *mut u32, EVENT_TRBS as u32);
        H::barrier();
        let ir = x.rt + RT_IR0;
        x.regs.w32(ir + IR_ERSTSZ, 1);
        x.regs.w64(ir + IR_ERDP, x.evt as u64);
        x.regs.w64(ir + IR_ERSTBA, erst as u64);
        // Polled: clear any pending interrupt and leave the interrupter disabled.
        x.regs.w32(ir + IR_IMAN, 1);

        x.opw(OP_USBCMD, USBCMD_RUN);
        x.wait_op(OP_USBSTS, USBSTS_HCH, 0)?;
        if x.opr(OP_USBSTS) & (USBSTS_HSE | USBSTS_HCE) != 0 {
            return Err(XhciError::ControllerError);
        }
        let report = XhciReport {
            version,
            max_slots,
            max_ports,
            context_bytes: csz,
            scratchpads,
        };
        Ok((x, report))
    }

    fn opr(&self, off: usize) -> u32 {
        self.regs.r32(self.op + off)
    }
    fn opw(&self, off: usize, v: u32) {
        self.regs.w32(self.op + off, v)
    }

    /// Wait until `reg & mask == want`, bounded on the clock.
    fn wait_op(&self, reg: usize, mask: u32, want: u32) -> Result<(), XhciError> {
        let started = H::now_ns();
        while self.opr(reg) & mask != want {
            if self.expired(started) {
                return Err(XhciError::Timeout);
            }
            core::hint::spin_loop();
        }
        Ok(())
    }

    /// Whether a wait that began at `started` is over.
    fn expired(&self, started: u64) -> bool {
        let now = H::now_ns();
        now.wrapping_sub(started) > self.budget_ns || now >= self.until_ns
    }

    fn check_addr(&self, a: usize) -> Result<(), XhciError> {
        if !self.ac64 && (a as u64) >> 32 != 0 {
            return Err(XhciError::Addressing);
        }
        Ok(())
    }

    /// Tighten (or restore) the completion budget for subsequent waits, in nanoseconds.
    pub fn set_budget_ns(&mut self, ns: u64) {
        self.budget_ns = ns;
    }

    pub fn max_ports(&self) -> u8 {
        self.max_ports
    }

    /// PORTSC of root port `port` (1-based).
    pub fn portsc(&self, port: u8) -> u32 {
        self.opr(OP_PORTSC + 0x10 * (port as usize - 1))
    }

    /// Port Status Change events seen (consumed while waiting for something else).
    pub fn port_events(&self) -> u64 {
        self.port_events
    }

    /// Whether an address nobody registered is refused, so a suite can prove the gate is live.
    pub fn dma_gate_refuses_unregistered(&self) -> bool {
        !self.dma.visible(0x7fff_0000_0000, 64) && !self.dma.visible(self.dcbaa, 2 * 4096)
    }

    /// DMA regions this controller holds.
    pub fn dma_regions(&self) -> usize {
        self.dma.live_regions()
    }

    /// The live grants, for an IOMMU suite to program (ADR-075).
    pub fn dma_grants(&self) -> Vec<crate::dma::Grant> {
        self.dma.grants()
    }

    fn ring_doorbell(&self, slot: u8, target: u32) {
        self.regs.w32(self.db + 4 * slot as usize, target);
    }

    /// The next event, if the controller has posted one. Advances the dequeue pointer and tells
    /// the controller (ERDP, clearing Event Handler Busy).
    pub fn poll_event(&mut self) -> Option<Trb> {
        let t = self.evt + self.evt_idx * TRB_BYTES;
        // SAFETY: `t` lies in the event ring frame this controller owns.
        unsafe {
            let control = read_volatile((t + 12) as *const u32);
            if (control & TRB_CYCLE != 0) != self.evt_cycle {
                return None;
            }
            H::barrier();
            let ev = Trb {
                param: read_volatile(t as *const u64),
                status: read_volatile((t + 8) as *const u32),
                control,
            };
            self.evt_idx += 1;
            if self.evt_idx == EVENT_TRBS {
                self.evt_idx = 0;
                self.evt_cycle = !self.evt_cycle;
            }
            let erdp = (self.evt + self.evt_idx * TRB_BYTES) as u64;
            self.regs.w64(self.rt + RT_IR0 + IR_ERDP, erdp | ERDP_EHB);
            Some(ev)
        }
    }

    /// Keep `ev` if it completes a watched interrupt transfer.
    fn hold(&mut self, ev: Trb) -> bool {
        let at = (ev.slot(), ((ev.control >> 16) & 0x1F) as u8);
        for i in 0..BANKS {
            if at.0 != 0 && self.watch[i] == at && self.held[i].is_none() {
                self.held[i] = Some(ev);
                return true;
            }
        }
        false
    }

    /// An interrupt completion kept while something else was waited for, else the next event.
    fn next_event(&mut self) -> Option<Trb> {
        self.held
            .iter_mut()
            .find_map(Option::take)
            .or_else(|| self.poll_event())
    }

    /// The next event of `kind`, noting Port Status Change events on the way. While a command is
    /// awaited, a transfer event is a dying device's last word and is dropped; any other event is
    /// refused. The budget is checked on every turn, so a flood of events cannot extend it.
    /// A completion of a watched interrupt transfer is held for its owner, not dropped or refused.
    fn wait_event(&mut self, kind: u32) -> Result<Trb, XhciError> {
        let started = H::now_ns();
        loop {
            match self.poll_event() {
                Some(ev) if ev.kind() == TRB_PORT_STATUS_CHANGE => self.note_port_change(),
                Some(ev) if ev.kind() == TRB_TRANSFER_EVENT && self.hold(ev) => {}
                Some(ev) if ev.kind() == kind => return Ok(ev),
                Some(ev) if kind == TRB_COMMAND_COMPLETION && ev.kind() == TRB_TRANSFER_EVENT => {}
                Some(_) => return Err(XhciError::Unexpected),
                None => {
                    // A transfer on a device that has been pulled out never completes.
                    if kind == TRB_TRANSFER_EVENT
                        && self.enum_port != 0
                        && self.portsc(self.enum_port) & PORTSC_CCS == 0
                    {
                        return Err(XhciError::Port);
                    }
                    core::hint::spin_loop();
                }
            }
            if self.expired(started) {
                return Err(XhciError::Timeout);
            }
        }
    }

    /// The event only says "look": what happened is read from the ports themselves, so the port
    /// number in the event is never trusted.
    fn note_port_change(&mut self) {
        self.port_events += 1;
        self.rescan = true;
    }

    /// Clear the change bits `sc` showed set on `port`. PED is RW1C and is never written.
    fn ack_port(&self, port: u8, sc: u32) {
        self.opw(
            OP_PORTSC + 0x10 * (port as usize - 1),
            PORTSC_PP | (sc & PORTSC_CHANGES),
        );
    }

    /// Disable every device slot, and forget their contexts. On success the controller no
    /// longer touches the device frames; on failure it may, and the caller halts it.
    /// A held hub keeps its own slot ([`Self::release_hub`]).
    pub fn release(&mut self) -> Result<(), XhciError> {
        self.release_bank(DEV)?;
        self.release_bank(KBD)?;
        self.release_bank(MOUSE)?;
        self.release_bank(STICK)
    }

    /// Forget the held hub and disable its slot. Nothing may be kept behind it.
    pub fn release_hub(&mut self) -> Result<(), XhciError> {
        self.release_bank(DEV)?;
        self.hub = None;
        self.release_bank(HUB)
    }

    fn release_bank(&mut self, bank: usize) -> Result<(), XhciError> {
        self.watch[bank] = (0, 0);
        self.held[bank] = None;
        let slot = self.slot[bank];
        if slot == 0 {
            return Ok(());
        }
        // SAFETY: a slot is enabled, so the controller is running; `slot` was range-checked.
        unsafe {
            self.command(0, TRB_DISABLE_SLOT << 10 | (slot as u32) << 24)?;
            write_volatile((self.dcbaa + 8 * slot as usize) as *mut u64, 0);
        }
        self.slot[bank] = 0;
        Ok(())
    }

    /// Issue one command and wait for the completion that names it. A command is the
    /// controller's work, which the boot search's clock never cuts: only Address Device waits on
    /// the device, and keeps the request's budget.
    unsafe fn command(&mut self, param: u64, control: u32) -> Result<Trb, XhciError> {
        let (budget, until) = (self.budget_ns, self.until_ns);
        self.until_ns = u64::MAX;
        if (control >> 10) & 0x3F != TRB_ADDRESS_DEVICE {
            self.budget_ns = budget.max(BUDGET_NS);
        }
        let done = self.issue(param, control);
        (self.budget_ns, self.until_ns) = (budget, until);
        done
    }

    unsafe fn issue(&mut self, param: u64, control: u32) -> Result<Trb, XhciError> {
        let at = self.cmd.push::<H>(param, 0, control);
        self.ring_doorbell(0, 0);
        let ev = match self.wait_event(TRB_COMMAND_COMPLETION) {
            Err(XhciError::Timeout) => {
                self.abort_command()?;
                return Err(XhciError::Timeout);
            }
            ev => ev?,
        };
        if ev.param != at {
            return Err(XhciError::Unexpected);
        }
        if ev.code() != CC_SUCCESS {
            return Err(XhciError::Command(ev.code()));
        }
        Ok(ev)
    }

    /// A command a device left unanswered (Address Device waits for it) still holds the command
    /// ring: abort it (§4.6.1.2), so that the next command runs. A controller that does not stop
    /// its ring has failed.
    fn abort_command(&mut self) -> Result<(), XhciError> {
        // With the ring not running, the write would be taken as a new ring pointer.
        if self.opr(OP_CRCR) & CRCR_CRR == 0 {
            return Err(XhciError::ControllerError);
        }
        self.budget_ns = self.budget_ns.max(BUDGET_NS);
        self.opw(OP_CRCR, CRCR_CA);
        loop {
            match self.wait_event(TRB_COMMAND_COMPLETION) {
                // The aborted command's own completion comes first.
                Ok(ev) if ev.code() != CC_COMMAND_RING_STOPPED => {}
                Ok(_) => return Ok(()),
                Err(_) => return Err(XhciError::ControllerError),
            }
        }
    }

    /// Context `i` of a context frame (input contexts count the Input Control Context as 0).
    fn ctx(&self, base: usize, i: usize) -> *mut u32 {
        (base + i * self.csz) as *mut u32
    }

    /// Reset root port `port`, enable a slot and address the device on it (§4.3). Any device
    /// addressed before is released first: there is one set of device frames. After an error the
    /// slot may still be enabled; [`Self::release`] ends it.
    ///
    /// # Safety
    /// The controller must be running (after [`Self::init`]).
    pub unsafe fn address(&mut self, port: u8) -> Result<UsbDevice, XhciError> {
        if port == 0 || port > self.max_ports {
            return Err(XhciError::Port);
        }
        self.release_bank(DEV)?;
        self.enum_port = port;
        let reg = OP_PORTSC + 0x10 * (port as usize - 1);
        if self.opr(reg) & PORTSC_CCS == 0 {
            return Err(XhciError::Port);
        }
        // Port reset (§4.3.1). PED is RW1C and must never be written as one, so the write carries
        // only Port Power and Port Reset.
        self.opw(reg, PORTSC_PP | PORTSC_PR);
        self.wait_op(reg, PORTSC_PRC, PORTSC_PRC)?;
        let sc = self.opr(reg);
        self.opw(reg, PORTSC_PP | (sc & PORTSC_CHANGES));
        if sc & PORTSC_PED == 0 {
            return Err(XhciError::Port);
        }
        let speed = ((sc >> PORTSC_SPEED_SHIFT) & 0xF) as u8;
        self.enumerate(port, speed, 0, 0)
    }

    /// Enable a slot and address the device that was just reset: on root port `port` when
    /// `hub_port` is 0, else on that port of the hub there (`tt`: Slot Context dword 2).
    unsafe fn enumerate(
        &mut self,
        port: u8,
        speed: u8,
        hub_port: u8,
        tt: u32,
    ) -> Result<UsbDevice, XhciError> {
        let max_packet0 = match speed {
            1 | 2 => 8,
            3 => 64,
            4 | 5 => 512,
            _ => return Err(XhciError::Port),
        };
        let ev = self.command(0, TRB_ENABLE_SLOT << 10)?;
        let slot = ev.slot();
        if slot == 0 || slot > self.slots_en || self.slot.contains(&slot) {
            return Err(XhciError::Unexpected);
        }
        self.slot[DEV] = slot;
        // No slot was enabled, so nothing reads the frames: a new ring must not show the
        // controller the last device's TRBs.
        for f in self.frames[DEV] {
            write_bytes(f as *mut u8, 0, crate::dma::PAGE);
        }
        let [ictx, octx, ep0, intr, buf] = self.frames[DEV];
        let mut dev = UsbDevice {
            slot,
            port,
            hub_port,
            speed,
            max_packet0,
            ictx,
            octx,
            ep0: Ring::new(ep0),
            intr: Ring::new(intr),
            buf,
        };
        write_volatile(
            (self.dcbaa + 8 * slot as usize) as *mut u64,
            dev.octx as u64,
        );

        // Input context: add the slot (A0) and EP0 (A1) contexts (§4.3.3).
        let icc = self.ctx(dev.ictx, 0);
        write_volatile(icc, 0);
        write_volatile(icc.add(1), 0b11);
        let sc0 = self.ctx(dev.ictx, 1);
        // One tier, so the route string is the hub's downstream port number alone.
        write_volatile(
            sc0,
            hub_port as u32 | (speed as u32) << SLOT_ROUTE_SPEED_SHIFT | 1 << SLOT_ENTRIES_SHIFT,
        );
        write_volatile(sc0.add(1), (port as u32) << SLOT_ROOT_PORT_SHIFT);
        write_volatile(sc0.add(2), tt);
        self.write_ep0(&dev);
        H::barrier();
        self.command(
            dev.ictx as u64,
            TRB_ADDRESS_DEVICE << 10 | (slot as u32) << 24,
        )?;
        let out = read_volatile(self.ctx(dev.octx, 0).add(3));
        if out >> 27 != SLOT_STATE_ADDRESSED || out & 0xFF == 0 {
            return Err(XhciError::State);
        }

        // A full/low-speed device's real EP0 packet size is in byte 7 of its device descriptor;
        // tell the controller if it differs from the 8 assumed (§4.6.7, Evaluate Context).
        let got = self.control(&mut dev, 0x80, 6, 0x0100, 0, 8)?;
        if got != 8 {
            return Err(XhciError::Descriptor);
        }
        let mps = read_volatile((dev.buf + 7) as *const u8) as u16;
        if speed <= 2 && mps != dev.max_packet0 {
            if !matches!(mps, 8 | 16 | 32 | 64) {
                return Err(XhciError::Descriptor);
            }
            dev.max_packet0 = mps;
            write_volatile(icc, 0);
            write_volatile(icc.add(1), 0b10);
            self.write_ep0(&dev);
            H::barrier();
            self.command(
                dev.ictx as u64,
                TRB_EVALUATE_CTX << 10 | (slot as u32) << 24,
            )?;
        }
        Ok(dev)
    }

    /// EP0's context in the input context: control, three retries, its packet size, its ring.
    unsafe fn write_ep0(&self, dev: &UsbDevice) {
        let ep = self.ctx(dev.ictx, 2);
        write_volatile(ep, 0);
        write_volatile(
            ep.add(1),
            3 << 1 | EP_TYPE_CONTROL << 3 | (dev.max_packet0 as u32) << 16,
        );
        write_volatile(ep.add(2) as *mut u64, dev.ep0.dequeue());
        write_volatile(ep.add(4), 8);
    }

    /// The next transfer event for `slot`; any event for another slot is refused.
    fn transfer_event(&mut self, slot: u8) -> Result<Trb, XhciError> {
        let ev = self.wait_event(TRB_TRANSFER_EVENT)?;
        if ev.slot() != slot {
            return Err(XhciError::Unexpected);
        }
        Ok(ev)
    }

    /// One control transfer on EP0 (USB 2.0 §9.3; TRBs §6.4.1.2). `len` bytes of data move
    /// through the device buffer, IN or OUT as `req_type` says. Returns the bytes the data stage
    /// moved; a short IN is reported, never padded.
    ///
    /// # Safety
    /// `dev` must be a device this controller addressed.
    pub unsafe fn control(
        &mut self,
        dev: &mut UsbDevice,
        req_type: u8,
        request: u8,
        value: u16,
        index: u16,
        len: u16,
    ) -> Result<usize, XhciError> {
        if len as usize > CTRL_BUF || !self.dma.visible(dev.buf, CTRL_BUF) {
            return Err(XhciError::Memory);
        }
        self.enum_port = dev.port;
        let dir_in = req_type & 0x80 != 0;
        let setup = req_type as u64
            | (request as u64) << 8
            | (value as u64) << 16
            | (index as u64) << 32
            | (len as u64) << 48;
        let trt = match (len, dir_in) {
            (0, _) => 0,
            (_, true) => 3,
            (_, false) => 2,
        };
        let s = dev
            .ep0
            .push::<H>(setup, 8, TRB_SETUP << 10 | TRB_IDT | trt << 16);
        let d = (len > 0).then(|| {
            let dir = if dir_in { TRB_DIR_IN } else { 0 };
            dev.ep0.push::<H>(
                dev.buf as u64,
                len as u32,
                TRB_DATA << 10 | dir | TRB_IOC | TRB_ISP,
            )
        });
        let st_dir = if len == 0 || !dir_in { TRB_DIR_IN } else { 0 };
        let st = dev.ep0.push::<H>(0, 0, TRB_STATUS << 10 | st_dir | TRB_IOC);
        self.ring_doorbell(dev.slot, 1);

        let ours = |p: u64| p == s || Some(p) == d || p == st;
        let mut moved = 0usize;
        if let Some(d) = d {
            let ev = self.transfer_event(dev.slot)?;
            if !ours(ev.param) {
                return Err(XhciError::Unexpected);
            }
            let residual = (ev.status & 0xFF_FFFF) as usize;
            match ev.code() {
                CC_SUCCESS | CC_SHORT_PACKET if ev.param == d && residual <= len as usize => {
                    moved = len as usize - residual
                }
                CC_SUCCESS | CC_SHORT_PACKET => return Err(XhciError::Unexpected),
                c => return Err(XhciError::Transfer(c)),
            }
        }
        let ev = self.transfer_event(dev.slot)?;
        if !ours(ev.param) {
            return Err(XhciError::Unexpected);
        }
        match ev.code() {
            CC_SUCCESS if ev.param == st => Ok(moved),
            CC_SUCCESS => Err(XhciError::Unexpected),
            c => Err(XhciError::Transfer(c)),
        }
    }

    /// GET_DESCRIPTOR into the device buffer; returns the bytes read.
    unsafe fn descriptor(
        &mut self,
        dev: &mut UsbDevice,
        kind: u8,
        len: u16,
    ) -> Result<&[u8], XhciError> {
        let got = self.control(dev, 0x80, 6, (kind as u16) << 8, 0, len)?;
        Ok(core::slice::from_raw_parts(dev.buf as *const u8, got))
    }

    /// Read the device and configuration descriptors and find a HID boot keyboard.
    ///
    /// # Safety
    /// `dev` must be a device this controller addressed.
    pub unsafe fn find_boot_keyboard(
        &mut self,
        dev: &mut UsbDevice,
    ) -> Result<BootKeyboardDesc, XhciError> {
        self.device_class(dev)?;
        parse_boot_keyboard(self.configuration(dev)?)
    }

    /// The device descriptor's bDeviceClass.
    unsafe fn device_class(&mut self, dev: &mut UsbDevice) -> Result<u8, XhciError> {
        let d = self.descriptor(dev, 1, 18)?;
        if d.len() != 18 || d[0] != 18 || d[1] != 1 {
            return Err(XhciError::Descriptor);
        }
        Ok(d[4])
    }

    /// The first configuration descriptor, whole.
    unsafe fn configuration(&mut self, dev: &mut UsbDevice) -> Result<&[u8], XhciError> {
        let head = self.descriptor(dev, 2, 9)?;
        if head.len() != 9 || head[1] != 2 {
            return Err(XhciError::Descriptor);
        }
        let total = u16::from_le_bytes([head[2], head[3]]);
        if (total as usize) < 9 || total as usize > CTRL_BUF {
            return Err(XhciError::Descriptor);
        }
        let all = self.descriptor(dev, 2, total)?;
        if all.len() != total as usize {
            return Err(XhciError::Descriptor);
        }
        Ok(all)
    }

    /// SET_CONFIGURATION, SET_PROTOCOL(boot), then Configure Endpoint for the keyboard's
    /// interrupt-IN endpoint and post the first report transfer (§4.6.6, HID 1.11 §7.2.6).
    ///
    /// # Safety
    /// `dev` must be a device this controller addressed and `desc` what it described.
    pub unsafe fn configure_keyboard(
        &mut self,
        dev: UsbDevice,
        desc: BootKeyboardDesc,
    ) -> Result<Keyboard, XhciError> {
        self.configure_hid(dev, desc, false)
    }

    unsafe fn configure_hid(
        &mut self,
        mut dev: UsbDevice,
        desc: BootKeyboardDesc,
        mouse: bool,
    ) -> Result<Keyboard, XhciError> {
        if mouse && (desc.max_packet as usize) < MOUSE_REPORT_MIN {
            return Err(XhciError::Descriptor);
        }
        self.control(&mut dev, 0x00, 9, desc.config_value as u16, 0, 0)?;
        self.control(&mut dev, 0x21, 0x0B, 0, desc.interface as u16, 0)?;

        let dci = self.configure_interrupt_in(&dev, &desc, 0, 0, 0)?;
        let bank = bank_of(mouse);
        self.release_bank(bank)?;
        self.frames.swap(DEV, bank);
        self.slot.swap(DEV, bank);
        self.watch[bank] = (dev.slot, dci);
        let mut kb = Keyboard {
            dev,
            desc,
            dci,
            mouse,
            pending: 0,
        };
        self.post_report(&mut kb);
        Ok(kb)
    }

    /// Configure Endpoint for `desc`'s interrupt-IN endpoint. The Slot Context keeps what Address
    /// Device was told (route, speed, root port, TT); `hub`, `ports` and `ttt` mark a hub.
    unsafe fn configure_interrupt_in(
        &mut self,
        dev: &UsbDevice,
        desc: &BootKeyboardDesc,
        hub: u32,
        ports: u8,
        ttt: u32,
    ) -> Result<u8, XhciError> {
        let dci = (desc.endpoint & 0x0F) * 2 + 1;
        let icc = self.ctx(dev.ictx, 0);
        write_volatile(icc, 0);
        write_volatile(icc.add(1), 1 | 1 << dci);
        let sc0 = self.ctx(dev.ictx, 1);
        let kept = read_volatile(sc0) & !(0x1F << SLOT_ENTRIES_SHIFT);
        write_volatile(sc0, kept | hub | (dci as u32) << SLOT_ENTRIES_SHIFT);
        let kept = read_volatile(sc0.add(1));
        write_volatile(sc0.add(1), kept | (ports as u32) << SLOT_PORTS_SHIFT);
        let kept = read_volatile(sc0.add(2));
        write_volatile(sc0.add(2), kept | ttt << SLOT_TTT_SHIFT);
        let ep = self.ctx(dev.ictx, dci as usize + 1);
        write_volatile(ep, (xhci_interval(dev.speed, desc.interval) as u32) << 16);
        write_volatile(
            ep.add(1),
            3 << 1 | EP_TYPE_INTERRUPT_IN << 3 | (desc.max_packet as u32) << 16,
        );
        write_volatile(ep.add(2) as *mut u64, dev.intr.dequeue());
        write_volatile(ep.add(4), (desc.max_packet as u32) << 16 | 8);
        H::barrier();
        self.command(
            dev.ictx as u64,
            TRB_CONFIGURE_EP << 10 | (dev.slot as u32) << 24,
        )?;
        if read_volatile(self.ctx(dev.octx, dci as usize)) & 0x7 != EP_STATE_RUNNING {
            return Err(XhciError::State);
        }
        Ok(dci)
    }

    unsafe fn post_report(&mut self, kb: &mut Keyboard) {
        let buf = kb.dev.buf + REPORT_OFF;
        let len = kb.transfer_len();
        write_bytes(buf as *mut u8, 0, len);
        kb.pending =
            kb.dev
                .intr
                .push::<H>(buf as u64, len as u32, TRB_NORMAL << 10 | TRB_IOC | TRB_ISP);
        self.ring_doorbell(kb.dev.slot, kb.dci as u32);
    }

    /// A report, if the keyboard sent one since the last call; never waits. A report that is not
    /// exactly eight bytes (a mouse: at least [`MOUSE_REPORT_MIN`]), or an event that is not the pending transfer's, is an error.
    pub fn poll_report(&mut self, kb: &mut Keyboard) -> Result<Option<[u8; 8]>, XhciError> {
        let ev = loop {
            match self.next_event() {
                None => return Ok(None),
                Some(ev) if ev.kind() == TRB_PORT_STATUS_CHANGE => self.note_port_change(),
                Some(ev) if self.is_hub_event(ev) => self.hub_event(ev)?,
                Some(ev) => break ev,
            }
        };
        if ev.kind() != TRB_TRANSFER_EVENT || ev.slot() != kb.dev.slot {
            return Err(XhciError::Unexpected);
        }
        self.report(kb, ev).map(Some)
    }

    /// The report a transfer event for `kb` finished, with the next transfer posted.
    fn report(&mut self, kb: &mut Keyboard, ev: Trb) -> Result<[u8; REPORT_BYTES], XhciError> {
        if ev.param != kb.pending {
            return Err(XhciError::Unexpected);
        }
        match ev.code() {
            CC_SUCCESS | CC_SHORT_PACKET => {}
            c => return Err(XhciError::Transfer(c)),
        }
        // The residual is the device's word: more than was asked for is as wrong as too little.
        let len = kb.transfer_len();
        let least = if kb.mouse { MOUSE_REPORT_MIN } else { len };
        let residual = (ev.status & 0xFF_FFFF) as usize;
        if residual > len - least {
            return Err(XhciError::Descriptor);
        }
        let mut r = [0u8; REPORT_BYTES];
        // SAFETY: the report area of the device buffer, which the controller just finished.
        unsafe {
            for (i, b) in r.iter_mut().enumerate().take(len - residual) {
                *b = read_volatile((kb.dev.buf + REPORT_OFF + i) as *const u8);
            }
            self.post_report(kb);
        }
        Ok(r)
    }

    /// Address the device on `port` and configure it as a boot keyboard. After an error the slot
    /// may still be enabled; [`Self::release`] ends it.
    /// A hub is configured and held instead (`Ok(None)`).
    ///
    /// # Safety
    /// The controller must be running (after [`Self::init`]).
    pub unsafe fn try_port(
        &mut self,
        port: u8,
    ) -> Result<Option<Keyboard>, (BindStage, XhciError)> {
        self.open_port(port, false, &mut false, KEYBOARD_ONLY)
            .map(Found::hid)
    }

    /// [`Self::try_port`], telling the caller whether the device said it is a hub. `let_go`: a
    /// held hub is given up for a new one even with devices on it, none being a keyboard.
    unsafe fn open_port(
        &mut self,
        port: u8,
        let_go: bool,
        is_hub: &mut bool,
        want: Want,
    ) -> Result<Found, (BindStage, XhciError)> {
        let mut dev = self.address(port).map_err(|e| (BindStage::Address, e))?;
        let class = self
            .device_class(&mut dev)
            .map_err(|e| (BindStage::Describe, e))?;
        if class == CLASS_HUB {
            *is_hub = true;
            self.hubs_seen[port as usize] = true;
            if let Some(held) = &self.hub {
                // An empty hub is let go: the new one may have the keyboard.
                if !let_go && held.connected != 0 {
                    return Err((BindStage::Describe, XhciError::SecondHub));
                }
                self.hub = None;
                self.release_bank(HUB)
                    .map_err(|e| (BindStage::Describe, e))?;
            }
            self.setup_hub(dev)?;
            return Ok(Found::Hub);
        }
        self.function_on(dev, want)
    }

    /// Configure what the addressed device is, of what is wanted: a boot keyboard, a boot mouse
    /// or a storage stick, in that order.
    unsafe fn function_on(
        &mut self,
        mut dev: UsbDevice,
        want: Want,
    ) -> Result<Found, (BindStage, XhciError)> {
        let describe = |e| (BindStage::Describe, e);
        let configure = |e| (BindStage::Configure, e);
        let cfg = self.configuration(&mut dev).map_err(describe)?;
        match parse_hid(cfg, want) {
            Err(XhciError::NotKeyboard) if want.stick => {
                let desc = parse_mass_storage(cfg).map_err(describe)?;
                let stick = self.setup_stick(dev, desc).map_err(configure)?;
                Ok(Found::Stick(stick))
            }
            hid => {
                let (desc, mouse) = hid.map_err(describe)?;
                self.configure_hid(dev, desc, mouse)
                    .map(Found::Hid)
                    .map_err(configure)
            }
        }
    }

    /// One class request to the hub or to one of its ports, with no data.
    unsafe fn hub_set(
        &mut self,
        dev: &mut UsbDevice,
        req_type: u8,
        request: u8,
        feature: u16,
        port: u8,
    ) -> Result<(), XhciError> {
        self.control(dev, req_type, request, feature, port as u16, 0)
            .map(|_| ())
    }

    /// GET_STATUS of port `port`, or of the hub (`port` 0): the status and change words.
    unsafe fn hub_status(
        &mut self,
        dev: &mut UsbDevice,
        port: u8,
    ) -> Result<(u16, u16), XhciError> {
        let rt = if port == 0 { RT_HUB_IN } else { RT_PORT_IN };
        if self.control(dev, rt, REQ_GET_STATUS, 0, port as u16, 4)? != 4 {
            return Err(XhciError::Descriptor);
        }
        let v = u32::from_le(read_volatile(dev.buf as *const u32));
        Ok((v as u16, (v >> 16) as u16))
    }

    /// Make the class 9 device just addressed the held hub (USB 2.0 §11, xHCI §4.6.6): configure
    /// it, mark its slot a hub, power its ports and note which have a device. Every number it
    /// reports is bounded before use.
    unsafe fn setup_hub(&mut self, mut dev: UsbDevice) -> Result<(), (BindStage, XhciError)> {
        let describe = |e| (BindStage::Describe, e);
        let configure = |e| (BindStage::Configure, e);
        // A SuperSpeed hub has another descriptor, other status words and a depth to be set.
        if dev.speed >= 4 {
            return Err(describe(XhciError::UnsupportedHub));
        }
        let desc = self
            .configuration(&mut dev)
            .and_then(parse_hub)
            .map_err(describe)?;
        self.control(&mut dev, 0x00, 9, desc.config_value as u16, 0, 0)
            .map_err(configure)?;
        let got = self
            .control(
                &mut dev,
                RT_HUB_IN,
                REQ_GET_DESCRIPTOR,
                (DESC_HUB as u16) << 8,
                0,
                HUB_DESC_MAX,
            )
            .map_err(describe)?;
        let mut d = [0u8; HUB_DESC_MIN];
        for (i, b) in d.iter_mut().enumerate() {
            *b = read_volatile((dev.buf + i) as *const u8);
        }
        let length = d[0] as usize;
        if got < HUB_DESC_MIN || length < HUB_DESC_MIN || length > got || d[1] != DESC_HUB {
            return Err(describe(XhciError::Descriptor));
        }
        let ports = d[2];
        if ports == 0 || ports > HUB_MAX_PORTS {
            return Err(describe(XhciError::UnsupportedHub));
        }
        // Think time exists only in a high-speed hub's transaction translator.
        let ttt = if dev.speed == 3 {
            (d[3] as u32 >> 5) & 0x3
        } else {
            0
        };
        // bPwrOn2PwrGood counts 2 ms units.
        let power_ns = d[5] as u64 * 2_000_000;
        let dci = self
            .configure_interrupt_in(&dev, &desc, SLOT_HUB, ports, ttt)
            .map_err(configure)?;
        for port in 1..=ports {
            self.hub_set(&mut dev, RT_PORT_OUT, REQ_SET_FEATURE, PORT_POWER, port)
                .map_err(configure)?;
        }
        // The hub names this wait: the boot search's clock bounds it.
        pause::<H>(power_ns.min(self.until_ns.saturating_sub(H::now_ns())));
        // The hub moves to its own bank, leaving the device bank free for what is behind it.
        self.frames.swap(DEV, HUB);
        self.slot.swap(DEV, HUB);
        self.watch[HUB] = (dev.slot, dci);
        let mut hub = Hub {
            dev,
            ports,
            dci,
            pending: 0,
            rescan: false,
            connected: 0,
            settle: [0; HUB_MAX_PORTS as usize],
        };
        let scanned = self.scan_hub(&mut hub);
        let now = H::now_ns().max(1);
        hub.settle_connected(0, now);
        self.hub = Some(hub);
        if let Err(e) = scanned {
            // A hub that cannot be read is not held.
            self.release_hub().map_err(configure)?;
            return Err(configure(e));
        }
        Ok(())
    }

    /// Read every hub port, clear what changed and post the next status-change transfer. Returns
    /// the ports whose connection changed and the ports enabled with a device, as bit masks.
    unsafe fn scan_hub(&mut self, hub: &mut Hub) -> Result<(u16, u16), XhciError> {
        let (_, hub_change) = self.hub_status(&mut hub.dev, 0)?;
        for bit in 0..HUB_CHANGE_BITS {
            if hub_change & 1 << bit != 0 {
                self.hub_set(&mut hub.dev, RT_HUB_OUT, REQ_CLEAR_FEATURE, bit, 0)?;
            }
        }
        let (mut changed, mut enabled, mut connected) = (0u16, 0u16, 0u16);
        for port in 1..=hub.ports {
            let (status, change) = self.hub_status(&mut hub.dev, port)?;
            for bit in 0..PORT_CHANGE_BITS {
                if change & 1 << bit != 0 {
                    let feature = C_PORT_CONNECTION + bit;
                    self.hub_set(&mut hub.dev, RT_PORT_OUT, REQ_CLEAR_FEATURE, feature, port)?;
                }
            }
            if change & HUB_C_CONNECTION != 0 {
                changed |= 1 << port;
            }
            if status & HUB_PORT_CONNECTION != 0 {
                connected |= 1 << port;
                if status & HUB_PORT_ENABLE != 0 {
                    enabled |= 1 << port;
                }
            }
        }
        hub.connected = connected;
        if hub.pending == 0 {
            // One bit for the hub and one per port.
            let len = (hub.ports as u32 + 1).div_ceil(8);
            let buf = hub.dev.buf + REPORT_OFF;
            hub.pending =
                hub.dev
                    .intr
                    .push::<H>(buf as u64, len, TRB_NORMAL << 10 | TRB_IOC | TRB_ISP);
            self.ring_doorbell(hub.dev.slot, hub.dci as u32);
        }
        Ok((changed, enabled))
    }

    fn is_hub_event(&self, ev: Trb) -> bool {
        ev.kind() == TRB_TRANSFER_EVENT
            && self.hub.as_ref().is_some_and(|h| {
                ev.slot() == h.dev.slot && (ev.control >> 16) & 0x1F == h.dci as u32
            })
    }

    /// The status-change transfer completed. Which bits it set is not trusted: every port is read.
    fn hub_event(&mut self, ev: Trb) -> Result<(), XhciError> {
        let Some(hub) = self.hub.as_mut() else {
            return Ok(());
        };
        if !matches!(ev.code(), CC_SUCCESS | CC_SHORT_PACKET) {
            return Err(XhciError::Transfer(ev.code()));
        }
        if ev.param != hub.pending {
            return Err(XhciError::Unexpected);
        }
        hub.pending = 0;
        hub.rescan = true;
        Ok(())
    }

    /// Reset port `port` of the held hub and configure the boot keyboard on it (§11.5.1.5,
    /// §4.3). After an error the device slot may still be enabled; [`Self::release`] ends it.
    unsafe fn try_hub_port(
        &mut self,
        port: u8,
        want: Want,
    ) -> Result<Found, (BindStage, XhciError)> {
        let address = |e| (BindStage::Address, e);
        let mut hub = self.hub.take().ok_or(address(XhciError::Port))?;
        let reset = self.reset_hub_port(&mut hub.dev, port);
        let (root, hub_speed, hub_slot) = (hub.dev.port, hub.dev.speed, hub.dev.slot);
        self.hub = Some(hub);
        let speed = reset.map_err(address)?;
        self.release_bank(DEV).map_err(address)?;
        // A low- or full-speed device behind a high-speed hub is reached through its TT.
        let tt = if hub_speed == 3 && speed < 3 {
            hub_slot as u32 | (port as u32) << SLOT_TT_PORT_SHIFT
        } else {
            0
        };
        let mut dev = self.enumerate(root, speed, port, tt).map_err(address)?;
        let class = self
            .device_class(&mut dev)
            .map_err(|e| (BindStage::Describe, e))?;
        if class == CLASS_HUB {
            return Err((BindStage::Describe, XhciError::HubTier));
        }
        self.function_on(dev, want)
    }

    /// Reset a hub port and return the speed of what came out of it enabled.
    unsafe fn reset_hub_port(&mut self, hub: &mut UsbDevice, port: u8) -> Result<u8, XhciError> {
        self.hub_set(hub, RT_PORT_OUT, REQ_SET_FEATURE, PORT_RESET, port)?;
        let started = H::now_ns();
        let status = loop {
            let (status, change) = self.hub_status(hub, port)?;
            if change & HUB_C_RESET != 0 {
                break status;
            }
            if self.expired(started) {
                return Err(XhciError::Timeout);
            }
        };
        // wPortChange bit 4 is C_PORT_RESET.
        let done = C_PORT_CONNECTION + 4;
        self.hub_set(hub, RT_PORT_OUT, REQ_CLEAR_FEATURE, done, port)?;
        if status & (HUB_PORT_CONNECTION | HUB_PORT_ENABLE) != HUB_PORT_CONNECTION | HUB_PORT_ENABLE
        {
            return Err(XhciError::Port);
        }
        pause::<H>(RESET_RECOVERY_NS);
        Ok(if status & HUB_PORT_LOW_SPEED != 0 {
            2
        } else if status & HUB_PORT_HIGH_SPEED != 0 {
            3
        } else {
            1
        })
    }

    /// The boot-time walk of a hub just found: the first boot keyboard behind it.
    unsafe fn bind_behind_hub(&mut self) -> Result<Option<Keyboard>, (BindStage, XhciError)> {
        let Some(hub) = self.hub.as_mut() else {
            return Ok(None);
        };
        let (root, ports, connected) = (hub.dev.port, hub.ports, hub.connected);
        hub.settle = [0; HUB_MAX_PORTS as usize];
        pause::<H>(DEBOUNCE_NS);
        for port in (1..=ports).filter(|p| connected & 1 << p != 0) {
            if H::now_ns() >= self.until_ns {
                break;
            }
            match self.try_hub_port(port, KEYBOARD_ONLY) {
                Ok(found) => return Ok(found.hid()),
                Err((stage, e)) => {
                    self.release_bank(DEV)
                        .map_err(|e| (BindStage::Address, e))?;
                    if controller_fault(e) {
                        return Err((stage, e));
                    }
                    if !passed_over(e) || e == XhciError::HubTier {
                        self.pass_over(root, port, stage, e);
                    }
                    // A hub that no longer answers is not held.
                    if !self.hub_answers() {
                        self.release_hub().map_err(|e| (BindStage::Address, e))?;
                        break;
                    }
                }
            }
        }
        Ok(None)
    }

    unsafe fn hub_answers(&mut self) -> bool {
        let Some(mut hub) = self.hub.take() else {
            return false;
        };
        let answers = self.hub_status(&mut hub.dev, 0).is_ok();
        self.hub = Some(hub);
        answers
    }

    /// Name what the boot search passed over.
    fn pass_over(&mut self, port: u8, hub_port: u8, stage: BindStage, error: XhciError) {
        if let Some(free) = self.passed.iter_mut().find(|n| n.is_none()) {
            *free = Some(UsbNotice::GaveUp {
                port,
                hub_port,
                stage,
                error,
            });
        }
    }

    /// Try each connected root port in turn and configure the first HID boot keyboard found. A
    /// device that is not a boot keyboard (a mouse, a hub, a disk) is passed over, not failed:
    /// this runs on machines that are not gates (ADR-228). One that refuses is released, named and
    /// does not stop the search, which ends after [`BOOT_SEARCH_BUDGET_NS`] (ADR-331). `Ok(None)`
    /// = no keyboard found; an error is the controller's own failure, never a device's.
    /// The first hub is held, and the ports behind it are searched.
    ///
    /// # Safety
    /// The controller must be running (after [`Self::init`]).
    pub unsafe fn bind_keyboard(&mut self) -> Result<Option<Keyboard>, (BindStage, XhciError)> {
        let budget = self.budget_ns;
        self.budget_ns = budget.min(BOOT_REQUEST_BUDGET_NS);
        self.until_ns = H::now_ns().saturating_add(BOOT_SEARCH_BUDGET_NS);
        let found = self.search();
        (self.budget_ns, self.until_ns) = (budget, u64::MAX);
        if self.opr(OP_USBSTS) & (USBSTS_HCH | USBSTS_HSE | USBSTS_HCE) != 0 {
            return Err((BindStage::Address, XhciError::ControllerError));
        }
        found
    }

    unsafe fn search(&mut self) -> Result<Option<Keyboard>, (BindStage, XhciError)> {
        // The last hub that was set up and had no keyboard.
        let mut spare = None;
        for port in 1..=self.max_ports() {
            if self.portsc(port) & PORTSC_CCS == 0 {
                continue;
            }
            if H::now_ns() >= self.until_ns {
                self.pass_over(port, 0, BindStage::Address, XhciError::Timeout);
                break;
            }
            let mut is_hub = false;
            let found = match self.open_port(port, true, &mut is_hub, KEYBOARD_ONLY) {
                Ok(Found::Hub) => self.bind_behind_hub(),
                found => found.map(Found::hid),
            };
            match found {
                Ok(Some(kb)) => return Ok(Some(kb)),
                Ok(None) => spare = self.hub.as_ref().map(|h| h.dev.port).or(spare),
                Err((stage, e)) => {
                    self.release_bank(DEV)
                        .map_err(|e| (BindStage::Address, e))?;
                    if controller_fault(e) {
                        return Err((stage, e));
                    }
                    if is_hub || !passed_over(e) {
                        self.pass_over(port, 0, stage, e);
                    }
                }
            }
        }
        // A spare hub given up for one that then failed is set up again, to see a later plug.
        let spare = spare.filter(|_| H::now_ns() < self.until_ns);
        if let (None, Some(port)) = (&self.hub, spare) {
            match self.open_port(port, true, &mut false, KEYBOARD_ONLY) {
                // The hub was swapped for a keyboard meanwhile.
                Ok(Found::Hid(kb)) => return Ok(Some(kb)),
                Ok(_) => {}
                Err((stage, e)) => {
                    if controller_fault(e) {
                        return Err((stage, e));
                    }
                    self.release_bank(DEV)
                        .map_err(|e| (BindStage::Address, e))?
                }
            }
            if let Some(hub) = self.hub.as_mut() {
                hub.settle = [0; HUB_MAX_PORTS as usize];
            }
        }
        Ok(None)
    }

    /// Stop the controller and reset it, so nothing it was told about is touched after this
    /// (ADR-228: a driver leaves a machine quiet). Returns whether it halted within the budget.
    pub fn halt(&mut self) -> bool {
        self.opw(OP_USBCMD, self.opr(OP_USBCMD) & !USBCMD_RUN);
        let halted = self.wait_op(OP_USBSTS, USBSTS_HCH, USBSTS_HCH).is_ok();
        if halted {
            self.opw(OP_USBCMD, USBCMD_HCRST);
            let _ = self.wait_op(OP_USBCMD, USBCMD_HCRST, 0);
        }
        halted
    }

    /// Whether USBSTS says halted.
    pub fn is_halted(&self) -> bool {
        self.opr(OP_USBSTS) & USBSTS_HCH != 0
    }
}

impl<H: VirtioHal, R: NvmeRegs> Drop for Xhci<H, R> {
    fn drop(&mut self) {
        if !self.is_halted() {
            self.halt();
        }
    }
}

/// A device that is not for this driver, as opposed to one that refused.
fn passed_over(e: XhciError) -> bool {
    matches!(
        e,
        XhciError::NotKeyboard
            | XhciError::HubTier
            | XhciError::SecondHub
            | XhciError::UnsupportedHub
    )
}

/// The controller's or the driver's own failure, as opposed to what a device did (ADR-331).
fn controller_fault(e: XhciError) -> bool {
    matches!(
        e,
        XhciError::Unexpected
            | XhciError::Memory
            | XhciError::Addressing
            | XhciError::ControllerError
    )
}

/// Wait `ns` on the clock.
fn pause<H: VirtioHal>(ns: u64) {
    let started = H::now_ns();
    while H::now_ns().wrapping_sub(started) < ns {
        core::hint::spin_loop();
    }
}

/// The xHCI Interval field for an interrupt endpoint (§6.2.3.6): periods of 2^Interval x 125 us.
/// Full and low speed give bInterval in frames (1 ms); high and super speed give 2^(bInterval-1)
/// microframes.
pub fn xhci_interval(speed: u8, b_interval: u8) -> u8 {
    if speed >= 3 {
        b_interval.clamp(1, 16) - 1
    } else {
        let micro = (b_interval.max(1) as u32) * 8;
        ((31 - micro.leading_zeros()) as u8).clamp(3, 10)
    }
}

/// Walk a whole configuration descriptor and find the first interface that is a HID boot keyboard
/// (class 3, subclass 1, protocol 1) with an interrupt-IN endpoint. A descriptor whose lengths do
/// not tile the buffer is refused rather than read past.
pub fn parse_boot_keyboard(cfg: &[u8]) -> Result<BootKeyboardDesc, XhciError> {
    parse_interrupt_in(cfg, |d| d[5] == 3 && d[6] == 1 && d[7] == PROTOCOL_KEYBOARD)?
        .ok_or(XhciError::NotKeyboard)
}

/// The same for a HID boot mouse (protocol 2).
pub fn parse_boot_mouse(cfg: &[u8]) -> Result<BootKeyboardDesc, XhciError> {
    parse_interrupt_in(cfg, |d| d[5] == 3 && d[6] == 1 && d[7] == PROTOCOL_MOUSE)?
        .ok_or(XhciError::NotKeyboard)
}

/// Which boot devices a search takes: there is room for one keyboard and one mouse.
#[derive(Clone, Copy)]
struct Want {
    keyboard: bool,
    mouse: bool,
    stick: bool,
}

/// What [`Xhci::function_on`] bound.
enum Found {
    Hid(Keyboard),
    Hub,
    Stick(Stick),
}

impl Found {
    /// The keyboard of a search for one.
    fn hid(self) -> Option<Keyboard> {
        match self {
            Found::Hid(kb) => Some(kb),
            _ => None,
        }
    }
}

/// The boot search and [`Xhci::try_port`] look for a keyboard; a mouse is taken at run time.
const KEYBOARD_ONLY: Want = Want {
    keyboard: true,
    mouse: false,
    stick: false,
};

/// The wanted boot interface of a configuration, a keyboard first, and whether it is the mouse.
fn parse_hid(cfg: &[u8], want: Want) -> Result<(BootKeyboardDesc, bool), XhciError> {
    if want.keyboard {
        match parse_boot_keyboard(cfg) {
            Err(XhciError::NotKeyboard) => {}
            found => return found.map(|d| (d, false)),
        }
    }
    if want.mouse {
        return parse_boot_mouse(cfg).map(|d| (d, true));
    }
    Err(XhciError::NotKeyboard)
}

/// A hub's status-change endpoint: alternate setting 0 of its hub-class interface (§11.23.1),
/// which on a multi-TT hub is the single-TT one.
pub fn parse_hub(cfg: &[u8]) -> Result<BootKeyboardDesc, XhciError> {
    parse_interrupt_in(cfg, |d| d[3] == 0 && d[5] == CLASS_HUB)?.ok_or(XhciError::Descriptor)
}

/// The first interrupt-IN endpoint of an interface `wanted` accepts (its 9-byte descriptor).
fn parse_interrupt_in(
    cfg: &[u8],
    wanted: fn(&[u8]) -> bool,
) -> Result<Option<BootKeyboardDesc>, XhciError> {
    if cfg.len() < 9 || cfg[1] != 2 {
        return Err(XhciError::Descriptor);
    }
    let config_value = cfg[5];
    let mut at = 0usize;
    let mut kbd_iface: Option<u8> = None;
    while at < cfg.len() {
        let len = cfg[at] as usize;
        if len < 2 || at + len > cfg.len() {
            return Err(XhciError::Descriptor);
        }
        let d = &cfg[at..at + len];
        match d[1] {
            4 if len >= 9 => {
                kbd_iface = wanted(d).then_some(d[2]);
            }
            5 if len >= 7 => {
                if let Some(interface) = kbd_iface {
                    if d[2] & 0x80 != 0 && d[3] & 0x3 == 3 {
                        let max_packet = u16::from_le_bytes([d[4], d[5]]) & 0x7FF;
                        // Endpoint 0 is the control endpoint: configured as this one it would
                        // overwrite EP0's context.
                        if max_packet == 0 || d[2] & 0x0F == 0 {
                            return Err(XhciError::Descriptor);
                        }
                        return Ok(Some(BootKeyboardDesc {
                            config_value,
                            interface,
                            endpoint: d[2],
                            max_packet,
                            interval: d[6],
                        }));
                    }
                }
            }
            _ => {}
        }
        at += len;
    }
    Ok(None)
}

/// HID keyboard usage (HID Usage Tables §10) to the evdev key code the console's decoder speaks
/// (the same table Linux's `hid-input` uses). Zero means no key the console knows.
const HID_TO_EVDEV: [u8; 0x53] = [
    0, 0, 0, 0, // 0x00..0x03: none, ErrorRollOver, POSTFail, ErrorUndefined
    30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47, 17, 45,
    21, 44, // a..z
    2, 3, 4, 5, 6, 7, 8, 9, 10, 11, // 1..9, 0
    28, 1, 14, 15, 57, 12, 13, 26, 27, 43, 43, 39, 40, 41, 51, 52, 53, 58, // Enter..CapsLock
    59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88, // F1..F12
    99, 70, 119, 110, 102, 104, 111, 107, 109, 106, 105, 108, 103, // SysRq..Up
];
/// Modifier bits 0..7 of a boot report: LCtrl, LShift, LAlt, LGUI, RCtrl, RShift, RAlt, RGUI.
const MODIFIER_EVDEV: [u16; 8] = [29, 42, 56, 125, 97, 54, 100, 126];

/// Usage to evdev key code, or `None` for a usage the console has no key for.
pub fn usage_to_evdev(usage: u8) -> Option<u16> {
    match usage {
        0x58 => Some(96), // Keypad Enter
        u => HID_TO_EVDEV
            .get(u as usize)
            .copied()
            .filter(|&c| c != 0)
            .map(u16::from),
    }
}

/// Boot reports in, console bytes out: each report is compared with the last, and every key or
/// modifier that went down or up becomes one key event for the same decoder the virtio keyboard
/// uses (ADR-080), so a USB keyboard types exactly what any other keyboard types.
#[derive(Clone, Debug, Default)]
pub struct BootKeyboard {
    prev: [u8; REPORT_BYTES],
    dec: KeyDecoder,
    rollover: u64,
}

impl BootKeyboard {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reports refused as phantom states (ErrorRollOver and its siblings in every key slot).
    pub fn rollover_refusals(&self) -> u64 {
        self.rollover
    }

    /// Decode one report, appending the bytes it types to `out`.
    pub fn feed(&mut self, report: &[u8; REPORT_BYTES], out: &mut Vec<u8>) {
        let mut dec = core::mem::take(&mut self.dec);
        self.events(report, |ev| out.extend_from_slice(dec.feed(ev).as_slice()));
        self.dec = dec;
    }

    /// The key events one report means, as the virtio keyboard would have sent them. Order within
    /// a report: modifier presses, key releases, modifier releases, key presses, so a shift that
    /// went down with a letter shifts it and one that came up with a letter does not.
    pub fn events(&mut self, report: &[u8; REPORT_BYTES], mut emit: impl FnMut(RawEvent)) {
        let mut key = |code: u16, down: bool| {
            emit(RawEvent {
                ty: EV_KEY,
                code,
                value: down as u32,
            })
        };
        if report[2..].iter().any(|&u| (1..=3).contains(&u)) {
            self.rollover += 1;
            return;
        }
        let prev = self.prev;
        let (was, now) = (prev[0], report[0]);
        for (bit, &code) in MODIFIER_EVDEV.iter().enumerate() {
            if now & !was & (1 << bit) != 0 {
                key(code, true);
            }
        }
        for &u in prev[2..].iter().filter(|&&u| u >= 4) {
            if !report[2..].contains(&u) {
                if let Some(code) = usage_to_evdev(u) {
                    key(code, false);
                }
            }
        }
        for (bit, &code) in MODIFIER_EVDEV.iter().enumerate() {
            if was & !now & (1 << bit) != 0 {
                key(code, false);
            }
        }
        for &u in report[2..].iter().filter(|&&u| u >= 4) {
            if !prev[2..].contains(&u) {
                if let Some(code) = usage_to_evdev(u) {
                    key(code, true);
                }
            }
        }
        self.prev = *report;
    }
}

/// Boot mouse reports in, the events a relative pointer sends out: movement, then each button that
/// changed. Every button change ends its own batch, as a pointer batch carries one button.
#[derive(Clone, Copy, Debug, Default)]
pub struct BootMouse {
    buttons: u8,
}

impl BootMouse {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn events(&mut self, report: &[u8; REPORT_BYTES], mut emit: impl FnMut(RawEvent)) {
        let mut emit = |ty: u16, code: u16, value: u32| emit(RawEvent { ty, code, value });
        let mut open = false;
        for (axis, code) in [(report[1], REL_X), (report[2], REL_Y)] {
            if axis != 0 {
                emit(EV_REL, code, axis as i8 as i32 as u32);
                open = true;
            }
        }
        for (bit, code) in MOUSE_BUTTONS {
            if (report[0] ^ self.buttons) & bit != 0 {
                emit(EV_KEY, code, (report[0] & bit != 0) as u32);
                emit(EV_SYN, 0, 0);
                open = false;
            }
        }
        if open {
            emit(EV_SYN, 0, 0);
        }
        self.buttons = report[0];
    }
}

/// The boot invariant suite over a real controller (REQ-DRV-012): bring-up, the DMA gate, one
/// keyboard enumerated and configured, polling it raises no controller fault, and the controller
/// halts clean. `Ok(0)` when no USB keyboard is found: a controller with nothing on it, or only
/// devices that were refused, is a named skip after bring-up, not a failure (ADR-228, ADR-331). Returns the number of invariants proved, or
/// `(index, name)` of the first failure.
///
/// # Safety
/// As [`Xhci::init`].
pub unsafe fn device_suite<H: VirtioHal, R: NvmeRegs, F: FnMut(usize, bool, &str)>(
    regs: R,
    window: usize,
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
    let init = Xhci::<H, R>::init(regs, window);
    check!(
        "xhci: controller halted, reset and running (4 KiB pages, registers inside the window)",
        init.is_ok()
    );
    let Ok((mut x, _report)) = init else {
        unreachable!()
    };
    check!(
        "xhci: DMA gate refuses an address no structure registered",
        x.dma_gate_refuses_unregistered()
    );
    let bound = x.bind_keyboard();
    for passed in x.passed.iter_mut().filter_map(Option::take) {
        log(n, true, &alloc::format!("xhci: passed over, {passed}"));
    }
    if matches!(bound, Ok(None)) {
        return Ok(0);
    }
    check!(
        "xhci: a connected root port resets enabled, a slot is enabled and the device addressed",
        !matches!(bound, Err((BindStage::Address, _)))
    );
    check!(
        "xhci: device and configuration descriptors read whole; a HID boot keyboard found",
        !matches!(bound, Err((BindStage::Describe, _)))
    );
    check!(
        "xhci: configured in boot protocol, interrupt-IN endpoint Running, report transfer posted",
        bound.is_ok()
    );
    let Ok(Some(mut kb)) = bound else {
        unreachable!()
    };
    // What the keyboard sends in 20 ms is its own business (a held key, a hostile device): it is
    // decoded and dropped. Only the controller may fail this.
    let mut typed = Vec::new();
    let mut decoder = BootKeyboard::new();
    let mut clean = true;
    let started = H::now_ns();
    while H::now_ns().wrapping_sub(started) < 20_000_000 {
        match x.poll_report(&mut kb) {
            Ok(Some(r)) => decoder.feed(&r, &mut typed),
            Ok(None) => core::hint::spin_loop(),
            Err(e) if controller_fault(e) => clean = false,
            // The device's doing: named, and the console's polling lets it go.
            Err(e) => {
                log(
                    n,
                    true,
                    &alloc::format!("xhci: the keyboard failed a report ({e:?})"),
                );
                break;
            }
        }
    }
    check!(
        "xhci: polling the keyboard raises no controller fault",
        clean
    );
    check!(
        "xhci: the controller halts and resets, leaving nothing in flight",
        x.halt() && x.is_halted()
    );
    Ok(n)
}

/// What happened to the USB keyboard since it was last asked, for the caller's log line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbNotice {
    Attached {
        port: u8,
        /// The hub port it is on, or 0.
        hub_port: u8,
    },
    Detached {
        port: u8,
        hub_port: u8,
    },
    MouseAttached {
        port: u8,
        hub_port: u8,
    },
    MouseDetached {
        port: u8,
        hub_port: u8,
    },
    HubAttached {
        port: u8,
        ports: u8,
    },
    HubDetached {
        port: u8,
    },
    StickAttached {
        port: u8,
        hub_port: u8,
    },
    StickDetached {
        port: u8,
        hub_port: u8,
    },
    /// The storage device on `port` was let go: it is not a disk that can be used.
    StickRefused {
        port: u8,
        hub_port: u8,
        error: StickError,
    },
    /// The device on `port` was released at `stage`; the next change on the port tries again.
    GaveUp {
        port: u8,
        hub_port: u8,
        stage: BindStage,
        error: XhciError,
    },
    /// The controller itself answered wrongly and was halted.
    Halted {
        error: XhciError,
    },
}

impl core::fmt::Display for UsbNotice {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match *self {
            Self::Attached { port, hub_port: 0 } => write!(f, "keyboard attached on port {port}"),
            Self::Attached { port, hub_port } => {
                write!(f, "keyboard attached on port {port}, hub port {hub_port}")
            }
            Self::Detached { port, hub_port: 0 } => {
                write!(f, "keyboard detached from port {port}")
            }
            Self::Detached { port, hub_port } => {
                write!(f, "keyboard detached from port {port}, hub port {hub_port}")
            }
            Self::MouseAttached { port, hub_port: 0 } => {
                write!(f, "mouse attached on port {port}")
            }
            Self::MouseAttached { port, hub_port } => {
                write!(f, "mouse attached on port {port}, hub port {hub_port}")
            }
            Self::MouseDetached { port, hub_port: 0 } => {
                write!(f, "mouse detached from port {port}")
            }
            Self::MouseDetached { port, hub_port } => {
                write!(f, "mouse detached from port {port}, hub port {hub_port}")
            }
            Self::HubAttached { port, ports } => {
                write!(f, "hub attached on port {port} ({ports} ports)")
            }
            Self::HubDetached { port } => write!(f, "hub detached from port {port}"),
            Self::StickAttached { port, hub_port: 0 } => {
                write!(f, "USB disk attached on port {port}")
            }
            Self::StickAttached { port, hub_port } => {
                write!(f, "USB disk attached on port {port}, hub port {hub_port}")
            }
            Self::StickDetached { port, hub_port: 0 } => {
                write!(f, "USB disk detached from port {port}")
            }
            Self::StickDetached { port, hub_port } => {
                write!(f, "USB disk detached from port {port}, hub port {hub_port}")
            }
            Self::StickRefused {
                port,
                hub_port,
                error,
            } => {
                write!(f, "port {port}")?;
                if hub_port != 0 {
                    write!(f, ", hub port {hub_port}")?;
                }
                write!(f, ": disk not bound, {} ({error:?})", error.name())
            }
            Self::GaveUp {
                port,
                hub_port,
                stage,
                error,
            } => {
                write!(f, "port {port}")?;
                if hub_port != 0 {
                    write!(f, ", hub port {hub_port}")?;
                }
                write!(f, ": device not bound, {stage:?} refused ({error:?})")
            }
            Self::Halted { error } => write!(f, "controller halted ({error:?})"),
        }
    }
}

/// The one USB keyboard as input, come and go (ADR-255, ADR-290): reports are polled from the
/// controller when asked, turned into key events and queued, and ports that changed are attached
/// or detached. Polled from a foreground loop, never from an interrupt handler (ADR-080), because
/// enumeration waits. Nothing is allocated after [`Self::new`]. A controller that answers wrongly
/// is halted and the input reports nothing from then on; the error is kept for the operator.
pub struct KeyboardInput<H: VirtioHal, R: NvmeRegs> {
    x: Xhci<H, R>,
    kb: Option<Keyboard>,
    mouse: Option<Keyboard>,
    stick: Option<Stick>,
    reports: BootKeyboard,
    buttons: BootMouse,
    events: VecDeque<RawEvent>,
    /// The mouse's events, kept apart: they never reach the key decoder.
    pointer: VecDeque<RawEvent>,
    /// The console's decoder and the bytes of the key it decoded last.
    dec: KeyDecoder,
    keys: Keys,
    at: usize,
    /// Per root port: when it last changed, or 0 once dealt with.
    settle: Vec<u64>,
    notices: VecDeque<UsbNotice>,
    failed: Option<XhciError>,
}

/// Events drained per poll: a burst is bounded, the rest wait for the next ask.
const REPORTS_PER_POLL: usize = 8;
/// Key events one report can mean: eight modifiers, six releases and six presses.
const EVENTS_PER_REPORT: usize = 20;
/// Notices kept until the caller takes them; one poll makes at most two.
const NOTICES: usize = 4;
/// The queue's fixed size: a full poll of reports, then the releases of a detach.
const EVENT_QUEUE: usize = (REPORTS_PER_POLL + 1) * EVENTS_PER_REPORT;
/// Pointer events one mouse report can mean: two axes, and two buttons each with its batch end.
const POINTER_PER_REPORT: usize = 6;
const POINTER_QUEUE: usize = (REPORTS_PER_POLL + 1) * POINTER_PER_REPORT;

impl<H: VirtioHal, R: NvmeRegs> KeyboardInput<H, R> {
    /// `kb` is what [`Xhci::bind_keyboard`] found, `None` for a controller with no keyboard yet.
    pub fn new(mut x: Xhci<H, R>, kb: Option<Keyboard>) -> Self {
        // Whatever changed while nobody was looking is read on the first poll.
        x.rescan = true;
        let mut notices = VecDeque::with_capacity(NOTICES);
        notices.extend(x.passed.iter_mut().filter_map(Option::take));
        let settle = alloc::vec![0; x.max_ports() as usize];
        let mut input = KeyboardInput {
            x,
            kb,
            mouse: None,
            stick: None,
            reports: BootKeyboard::new(),
            buttons: BootMouse::new(),
            events: VecDeque::with_capacity(EVENT_QUEUE),
            pointer: VecDeque::with_capacity(POINTER_QUEUE),
            dec: KeyDecoder::new(),
            keys: Keys::EMPTY,
            at: 0,
            settle,
            notices,
            failed: None,
        };
        // The boot search stops at the keyboard: look at the rest for a mouse.
        input.revisit(0, 0);
        input
    }

    /// The next byte the keyboard typed, polling the controller only when none is queued.
    pub fn getc(&mut self) -> Option<u8> {
        // A console with no desktop has no use for a pointer.
        self.pointer.clear();
        if self.at >= self.keys.as_slice().len() {
            self.service();
        }
        loop {
            if let Some(&b) = self.keys.as_slice().get(self.at) {
                self.at += 1;
                return Some(b);
            }
            let ev = self.events.pop_front()?;
            self.keys = self.dec.feed(ev);
            self.at = 0;
        }
    }

    /// The next queued key event, for a desktop that decodes and routes it itself. Call
    /// [`Self::service`] first.
    pub fn pop_event(&mut self) -> Option<RawEvent> {
        self.events.pop_front()
    }

    /// The next queued mouse event, for a desktop's pointer. Take them all, so a batch is never
    /// left half delivered.
    pub fn pop_pointer(&mut self) -> Option<RawEvent> {
        self.pointer.pop_front()
    }

    /// Poll the controller, if every queued event has been taken: reports first, then ports.
    pub fn service(&mut self) {
        if !self.events.is_empty() || !self.pointer.is_empty() || self.failed.is_some() {
            return;
        }
        for _ in 0..REPORTS_PER_POLL {
            let Some(ev) = self.x.next_event() else {
                break;
            };
            let hid = if self.kb.as_ref().is_some_and(|k| k.dev.slot == ev.slot()) {
                Some(&mut self.kb)
            } else if self.mouse.as_ref().is_some_and(|m| m.dev.slot == ev.slot()) {
                Some(&mut self.mouse)
            } else {
                None
            };
            match (ev.kind(), hid.and_then(Option::as_mut)) {
                (TRB_PORT_STATUS_CHANGE, _) => self.x.note_port_change(),
                _ if self.x.is_hub_event(ev) => match self.x.hub_event(ev) {
                    Ok(()) => {}
                    Err(XhciError::Transfer(_)) => self.fail_hub(),
                    Err(e) => return self.fail(e),
                },
                (TRB_TRANSFER_EVENT, Some(hid)) => {
                    let mouse = hid.mouse;
                    match self.x.report(hid, ev) {
                        Ok(r) if mouse => self.decode_mouse(&r),
                        Ok(r) => self.decode(&r),
                        // The device's doing: let it go and keep the controller.
                        Err(XhciError::Transfer(_) | XhciError::Descriptor) => self.detach(mouse),
                        Err(e) => return self.fail(e),
                    }
                }
                // A late failure for a device already released.
                (TRB_TRANSFER_EVENT, _) if !matches!(ev.code(), CC_SUCCESS | CC_SHORT_PACKET) => {}
                _ => return self.fail(XhciError::Unexpected),
            }
        }
        self.ports();
    }

    /// Read every port after a change, then enumerate at most one that has settled.
    fn ports(&mut self) {
        if core::mem::take(&mut self.x.rescan) {
            let now = H::now_ns().max(1);
            for port in 1..=self.x.max_ports() {
                let mut sc = self.x.portsc(port);
                if sc & PORTSC_CHANGES != 0 {
                    self.x.ack_port(port, sc);
                    self.x.hubs_seen[port as usize] = false;
                    self.settle[port as usize - 1] = now;
                    // A change between the read and the clear raises no further event, so decide
                    // from the state after the clear.
                    sc = self.x.portsc(port);
                }
                // A device pulled out and put back shows connected but no longer enabled.
                let gone = sc & (PORTSC_CCS | PORTSC_PED) != PORTSC_CCS | PORTSC_PED;
                for mouse in [false, true] {
                    if gone && self.hid(mouse).is_some_and(|k| k.dev.port == port) {
                        self.detach(mouse);
                    }
                }
                if gone && self.stick.as_ref().is_some_and(|s| s.dev.port == port) {
                    self.detach_stick();
                }
                if gone && self.hub_root() == Some(port) {
                    self.drop_hub();
                }
            }
        }
        self.hub_ports();
        if (self.kb.is_some() && self.mouse.is_some() && self.stick.is_some())
            || self.failed.is_some()
        {
            return;
        }
        let now = H::now_ns();
        let due = |settle: &[u64]| {
            settle
                .iter()
                .position(|&t| t != 0 && now.wrapping_sub(t) >= DEBOUNCE_NS)
        };
        if let Some(i) = due(&self.settle) {
            self.settle[i] = 0;
            let port = i as u8 + 1;
            // The held hub's own port and a bound device's are left alone: addressing one again
            // would lose what is there.
            if self.x.portsc(port) & PORTSC_CCS != 0
                && self.hub_root() != Some(port)
                && !self.bound_at(port, 0)
            {
                self.attach(port, 0);
            }
        } else if let Some(hub) = self.x.hub.as_mut() {
            if let Some(i) = due(&hub.settle) {
                hub.settle[i] = 0;
                let (root, port) = (hub.dev.port, i as u8 + 1);
                if hub.connected & 1 << port != 0 && !self.bound_at(root, port) {
                    self.attach(root, port);
                }
            }
        }
    }

    fn hid(&self, mouse: bool) -> Option<&Keyboard> {
        if mouse {
            self.mouse.as_ref()
        } else {
            self.kb.as_ref()
        }
    }

    fn bound_at(&self, port: u8, hub_port: u8) -> bool {
        [false, true]
            .into_iter()
            .any(|m| self.hid(m).is_some_and(|k| k.at() == (port, hub_port)))
            || self
                .stick
                .as_ref()
                .is_some_and(|s| s.at() == (port, hub_port))
    }

    /// Mark every connected port to be looked at again, but the one a device just left. What is
    /// bound is skipped when its turn comes.
    fn revisit(&mut self, port: u8, hub_port: u8) {
        let now = H::now_ns().max(1);
        for p in 1..=self.x.max_ports() {
            if (hub_port != 0 || p != port)
                && !self.x.hubs_seen[p as usize]
                && self.x.portsc(p) & PORTSC_CCS != 0
            {
                self.settle[p as usize - 1] = now;
            }
        }
        if let Some(hub) = self.x.hub.as_mut() {
            hub.settle_connected(hub_port, now);
        }
    }

    fn hub_root(&self) -> Option<u8> {
        self.x.hub.as_ref().map(|h| h.dev.port)
    }

    /// Read the hub's ports if it reported a change.
    fn hub_ports(&mut self) {
        if self.failed.is_some() || !self.x.hub.as_ref().is_some_and(|h| h.rescan) {
            return;
        }
        let Some(mut hub) = self.x.hub.take() else {
            return;
        };
        hub.rescan = false;
        // SAFETY: the controller is running: it is halted only by `fail`, and then nothing polls.
        let scanned = unsafe { self.x.scan_hub(&mut hub) };
        self.x.hub = Some(hub);
        match scanned {
            Ok((changed, enabled)) => {
                let now = H::now_ns().max(1);
                if let Some(hub) = self.x.hub.as_mut() {
                    for p in 1..=hub.ports {
                        if changed & 1 << p != 0 {
                            hub.settle[p as usize - 1] = now;
                        }
                    }
                }
                for mouse in [false, true] {
                    let gone = self.hid(mouse).is_some_and(|k| {
                        let bit = 1u16 << k.dev.hub_port;
                        k.dev.hub_port != 0 && (changed & bit != 0 || enabled & bit == 0)
                    });
                    if gone {
                        self.detach(mouse);
                    }
                }
                let gone = self.stick.as_ref().is_some_and(|s| {
                    let (bit, hub_port) = (1u16 << s.dev.hub_port, s.dev.hub_port);
                    hub_port != 0 && (changed & bit != 0 || enabled & bit == 0)
                });
                if gone {
                    self.detach_stick();
                }
            }
            Err(e @ XhciError::Unexpected) => self.fail(e),
            // The hub's doing: let it go and keep the controller.
            Err(_) => self.fail_hub(),
        }
    }

    fn attach(&mut self, port: u8, hub_port: u8) {
        let held = self.hub_root();
        let want = Want {
            keyboard: self.kb.is_none(),
            mouse: self.mouse.is_none(),
            stick: self.stick.is_none(),
        };
        // SAFETY: the controller is running: it is halted only by `fail`, and then nothing polls.
        let found = unsafe {
            if hub_port == 0 {
                self.x.open_port(port, false, &mut false, want)
            } else {
                self.x.try_hub_port(hub_port, want)
            }
        };
        match found {
            Ok(Found::Hid(hid)) if hid.mouse => {
                self.mouse = Some(hid);
                self.note(UsbNotice::MouseAttached { port, hub_port });
            }
            Ok(Found::Hid(kb)) => {
                self.kb = Some(kb);
                self.note(UsbNotice::Attached { port, hub_port });
            }
            Ok(Found::Stick(mut stick)) => match self.x.probe_stick(&mut stick) {
                Ok(()) => {
                    self.stick = Some(stick);
                    self.note(UsbNotice::StickAttached { port, hub_port });
                }
                Err(error) => {
                    if let Err(e) = self.x.release_bank(STICK) {
                        return self.fail(e);
                    }
                    self.note(UsbNotice::StickRefused {
                        port,
                        hub_port,
                        error,
                    });
                }
            },
            Ok(Found::Hub) => {
                let ports = self.x.hub.as_ref().map_or(0, |h| h.ports);
                self.note(UsbNotice::HubAttached { port, ports });
            }
            Err((stage, error)) => {
                if self.x.release_bank(DEV).is_err() {
                    return self.fail(error);
                }
                // With a keyboard bound only a mouse is looked for, and most devices are none.
                if want.keyboard || !passed_over(error) {
                    self.note(UsbNotice::GaveUp {
                        port,
                        hub_port,
                        stage,
                        error,
                    });
                }
                if let (Some(old), None) = (held, self.hub_root()) {
                    self.settle[old as usize - 1] = H::now_ns().max(1);
                }
            }
        }
    }

    /// Let the keyboard or the mouse go: release what it held, disable its slot, and look again at
    /// every other connected port, where a second one may have been waiting.
    fn detach(&mut self, mouse: bool) {
        let held = if mouse {
            self.mouse.take()
        } else {
            self.kb.take()
        };
        let Some(hid) = held else {
            return;
        };
        let (port, hub_port) = hid.at();
        if mouse {
            self.release_buttons();
        } else {
            self.release_keys();
        }
        if let Err(e) = self.x.release_bank(hid.bank()) {
            return self.fail(e);
        }
        self.note(if mouse {
            UsbNotice::MouseDetached { port, hub_port }
        } else {
            UsbNotice::Detached { port, hub_port }
        });
        self.revisit(port, hub_port);
    }

    /// The stick left its port: let it go and look at the other ports, where a second one may
    /// have been waiting.
    fn detach_stick(&mut self) {
        if let Some((port, hub_port)) = self.drop_stick() {
            self.revisit(port, hub_port);
        }
    }

    /// The hub itself answered wrongly: drop it, and do not try it again until its port changes.
    fn fail_hub(&mut self) {
        let root = self.hub_root();
        self.drop_hub();
        if let Some(port) = root {
            self.settle[port as usize - 1] = 0;
        }
    }

    /// Let the hub go with everything behind it: every slot below it is disabled, then its own.
    fn drop_hub(&mut self) {
        let Some(port) = self.hub_root() else {
            return;
        };
        for mouse in [false, true] {
            if self.hid(mouse).is_some_and(|k| k.dev.hub_port != 0) {
                self.detach(mouse);
            }
        }
        if self.stick.as_ref().is_some_and(|s| s.dev.hub_port != 0) {
            self.detach_stick();
        }
        if self.failed.is_some() {
            return;
        }
        // Not `release_hub`: a device being enumerated keeps its slot.
        self.x.hub = None;
        if let Err(e) = self.x.release_bank(HUB) {
            return self.fail(e);
        }
        self.note(UsbNotice::HubDetached { port });
        // Unplugged: a hub refused as the second one may now be taken.
        if self.x.portsc(port) & PORTSC_CCS == 0 {
            let now = H::now_ns().max(1);
            for p in 1..=self.x.max_ports() {
                if !self.bound_at(p, 0) && self.x.portsc(p) & PORTSC_CCS != 0 {
                    self.settle[p as usize - 1] = now;
                }
            }
        }
    }

    fn note(&mut self, notice: UsbNotice) {
        if self.notices.len() < NOTICES {
            self.notices.push_back(notice);
        }
    }

    /// A report with nothing held, so no key or modifier stays down after its keyboard is gone.
    fn release_keys(&mut self) {
        self.decode(&[0; REPORT_BYTES]);
        self.reports = BootKeyboard::new();
    }

    fn decode(&mut self, report: &[u8; REPORT_BYTES]) {
        let events = &mut self.events;
        self.reports.events(report, |ev| events.push_back(ev));
    }

    fn release_buttons(&mut self) {
        self.decode_mouse(&[0; REPORT_BYTES]);
        self.buttons = BootMouse::new();
    }

    fn decode_mouse(&mut self, report: &[u8; REPORT_BYTES]) {
        let pointer = &mut self.pointer;
        self.buttons.events(report, |ev| pointer.push_back(ev));
    }

    fn fail(&mut self, e: XhciError) {
        self.release_keys();
        self.release_buttons();
        self.kb = None;
        self.mouse = None;
        self.stick = None;
        self.failed = Some(e);
        self.note(UsbNotice::Halted { error: e });
        self.x.halt();
    }

    /// The oldest attach, detach or refusal not yet taken, once.
    pub fn take_notice(&mut self) -> Option<UsbNotice> {
        self.notices.pop_front()
    }

    /// Whether a keyboard is bound now.
    pub fn is_bound(&self) -> bool {
        self.kb.is_some()
    }

    /// Whether a mouse is bound now.
    pub fn has_mouse(&self) -> bool {
        self.mouse.is_some()
    }

    /// Why the input stopped, if it did.
    pub fn failed(&self) -> Option<XhciError> {
        self.failed
    }

    /// DMA regions the controller holds: fixed at bring-up.
    pub fn dma_regions(&self) -> usize {
        self.x.dma_regions()
    }

    /// The live grants, for an IOMMU table (ADR-075): the controller keeps fetching rings.
    pub fn dma_grants(&self) -> Vec<crate::dma::Grant> {
        self.x.dma_grants()
    }

    /// Phantom (rollover) reports refused from the keyboard bound now.
    pub fn rollover_refusals(&self) -> u64 {
        self.reports.rollover_refusals()
    }
}
