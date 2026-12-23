//! Hosted proof of the xHCI driver (ADR-253) against a simulated controller with one USB keyboard
//! on a root port. The simulation follows the xHCI 1.2 ring, context and event protocol closely
//! enough to run the driver unchanged, and can be told to break it in named ways.

use kernel_core::nvme::NvmeRegs;
use kernel_core::storage::{BlockDevice, StorageError, BLOCK_SIZE};
use kernel_core::vinput::{BTN_LEFT, BTN_RIGHT, EV_KEY, EV_REL, EV_SYN, REL_X, REL_Y};
use kernel_core::virtioblk::VirtioHal;
use kernel_core::xhci::{
    device_suite, parse_boot_keyboard, usage_to_evdev, xhci_interval, BootKeyboard, Xhci,
    XhciError, CC_SHORT_PACKET, CC_STALL, CC_SUCCESS, MAP_LEN, TRB_ADDRESS_DEVICE,
    TRB_COMMAND_COMPLETION, TRB_CONFIGURE_EP, TRB_DATA, TRB_DISABLE_SLOT, TRB_ENABLE_SLOT,
    TRB_EVALUATE_CTX, TRB_LINK, TRB_NORMAL, TRB_PORT_STATUS_CHANGE, TRB_SETUP, TRB_STATUS,
    TRB_TRANSFER_EVENT,
};
use kernel_core::xhci::{
    parse_mass_storage, KeyboardInput, StickBlocks, StickError, UsbNotice, BOOT_REQUEST_BUDGET_NS,
    BOOT_SEARCH_BUDGET_NS, IO_BUDGET_NS, PROBE_BUDGET_NS, TRB_RESET_ENDPOINT, TRB_SET_TR_DEQUEUE,
    TRB_STOP_ENDPOINT,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

const PAGE: usize = 4096;

struct HostHal;

thread_local! {
    static LATE: RefCell<VecDeque<Late>> = const { RefCell::new(VecDeque::new()) };
    static FRAMES: AtomicU64 = const { AtomicU64::new(0) };
    static CLOCK: AtomicU64 = const { AtomicU64::new(0) };
}

impl VirtioHal for HostHal {
    fn now_ns() -> u64 {
        let now = CLOCK.with(|c| c.fetch_add(1_000_000, Ordering::Relaxed));
        LATE.with(|l| {
            let mut l = l.borrow_mut();
            while l.front().is_some_and(|e| e.due <= now) {
                let e = l.pop_front().unwrap();
                let t = e.at as usize;
                wr64(t, e.words.0);
                wr32(t + 8, e.words.1);
                wr32(t + 12, e.words.2);
            }
        });
        now
    }
    fn alloc_frame() -> Option<usize> {
        let layout = std::alloc::Layout::from_size_align(PAGE, PAGE).unwrap();
        // SAFETY: non-zero layout; leaked on purpose (a device frame lives as long as the test).
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        FRAMES.with(|c| c.fetch_add(1, Ordering::Relaxed));
        (!p.is_null()).then_some(p as usize)
    }
    fn barrier() {}
}

// Register map of the simulation (QEMU's layout).
const CAPLEN: usize = 0x40;
const RTS: usize = 0x1000;
const DB: usize = 0x2000;
const PORTS: usize = 8;
const KBD_PORT: usize = 1;

/// Named ways the simulated controller or keyboard misbehaves.
#[derive(Clone, Default)]
struct Faults {
    never_leaves_reset: bool,
    page_8k: bool,
    scratchpads: u32,
    csz64: bool,
    no_device: bool,
    full_speed_mps0: Option<u8>,
    /// Command completions name the TRB after the command.
    cmd_ptr_lie: bool,
    /// This command type completes with this code.
    cmd_code: Option<(u32, u8)>,
    /// Transfer events name another slot.
    xfer_slot_lie: bool,
    /// The device descriptor is cut to ten bytes.
    short_device_desc: bool,
    /// The interface is a boot mouse, not a keyboard.
    mouse: bool,
    /// SET_PROTOCOL stalls.
    stall_set_protocol: bool,
    /// The output context never reaches Addressed.
    state_lie: bool,
    /// The device is pulled out instead of answering after this many control transfers.
    unplug_after_transfers: Option<u32>,
    /// The device is pulled out as this command reaches the controller.
    unplug_on_command: Option<u32>,
    /// The device on [`HUB_ROOT`] is a hub of [`HUB_PORTS`] ports, at this speed.
    hub: Option<u32>,
    /// The hub descriptor, when it is to lie.
    hub_desc: Option<Vec<u8>>,
    /// GET_STATUS answers two bytes.
    short_hub_status: bool,
    /// A port reset never completes.
    hub_reset_hangs: bool,
    /// The device behind the hub says it is a hub.
    child_is_hub: bool,
    /// Every hub class request stalls.
    hub_stalls: bool,
    /// No hub class request is ever answered.
    hub_silent: bool,
    /// The hub answers until a port is to be reset, then nothing.
    hub_silent_from_reset: bool,
    /// A second hub, on [`HUB2_ROOT`].
    second_hub: bool,
    /// The second hub stalls every class request.
    second_hub_stalls: bool,
    /// The device on this root port (index) is a boot mouse.
    mouse_port: Option<usize>,
    /// The device on this hub port is a boot mouse.
    mouse_child: Option<u32>,
    /// The other device is a HID device with no boot protocol.
    not_boot: bool,
    /// The keyboard sends this report while the next hub request is being answered.
    press_during_hub_request: Option<[u8; 8]>,
    /// The device on this root port (index) is a USB disk.
    stick_port: Option<usize>,
    /// The device on this hub port is a USB disk.
    stick_child: Option<u32>,
    /// Devices that misbehave at one step of their enumeration.
    bad: Vec<(Where, Bad)>,
    /// The controller never completes a command, nor stops its command ring.
    cmd_dead: bool,
    /// The controller raises a host system error as a device's endpoint is configured.
    dies_at_endpoint: bool,
    /// Command completions are posted this long after the doorbell, as hardware posts them.
    command_delay_ns: u64,
}

/// A completion the controller has not posted yet: when it is due, where, and its words.
struct Late {
    due: u64,
    at: u64,
    words: (u64, u32, u32),
}

/// A root port (index) or a port of the hub.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Where {
    Root(usize),
    Child(u32),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Step {
    PortReset,
    Address,
    Desc8,
    Device,
    ConfigHead,
    Config,
    SetConfig,
    SetProtocol,
    Endpoint,
}

const STEPS: [Step; 9] = [
    Step::PortReset,
    Step::Address,
    Step::Desc8,
    Step::Device,
    Step::ConfigHead,
    Step::Config,
    Step::SetConfig,
    Step::SetProtocol,
    Step::Endpoint,
];

#[derive(Clone, PartialEq, Debug)]
enum Bad {
    Stall(Step),
    /// Never answers.
    Silent(Step),
    /// Pulls itself out.
    Leave(Step),
    /// Resets itself: the request fails and its port changes.
    Reset(Step),
    /// Answers with these bytes.
    Says(Step, Vec<u8>),
}

#[derive(Default)]
struct Ring {
    deq: u64,
    ccs: bool,
}

impl Ring {
    /// The next TRB the producer has handed over, following Link TRBs.
    fn next(&mut self) -> Option<(u64, u64, u32, u32)> {
        loop {
            let t = self.deq as usize;
            let control = rd32(t + 12);
            if (control & 1 != 0) != self.ccs {
                return None;
            }
            let (param, status) = (rd64(t), rd32(t + 8));
            if (control >> 10) & 0x3F == TRB_LINK {
                self.deq = param;
                if control & 2 != 0 {
                    self.ccs = !self.ccs;
                }
                continue;
            }
            self.deq += 16;
            return Some((t as u64, param, status, control));
        }
    }
}

fn rd32(a: usize) -> u32 {
    unsafe { (a as *const u32).read_volatile() }
}
fn rd64(a: usize) -> u64 {
    unsafe { (a as *const u64).read_volatile() }
}
fn wr32(a: usize, v: u32) {
    unsafe { (a as *mut u32).write_volatile(v) }
}
fn wr64(a: usize, v: u64) {
    unsafe { (a as *mut u64).write_volatile(v) }
}

#[derive(Default)]
struct Sim {
    f: Faults,
    running: bool,
    in_reset: bool,
    config: u32,
    crcr_lo: u32,
    dcbaa: u64,
    portsc: [u32; PORTS],
    cmd: Ring,
    erstsz: u32,
    erstba: u64,
    seg: u64,
    seg_size: u32,
    enq: u32,
    pcs: bool,
    reports: VecDeque<[u8; 8]>,
    mouse_reports: VecDeque<Vec<u8>>,
    commands: Vec<u32>,
    config_value: u8,
    protocol: Option<u16>,
    mps0: u16,
    /// Device slots enabled and not yet disabled.
    slots: u32,
    /// Per slot id, what the controller holds for it.
    dev: [Dev; 8],
    /// The hub's ports: (wPortStatus, wPortChange).
    hub_ports: [(u16, u16); HUB_PORTS],
    /// The second hub's ports.
    hub2_ports: [(u16, u16); HUB_PORTS],
    /// Slot Context dwords 0..3 as given to each Address Device and Configure Endpoint.
    addressed: Vec<[u32; 3]>,
    configured: Vec<[u32; 3]>,
    stick: Disk,
    /// The command a silent device holds the command ring with.
    stuck: Option<u64>,
    host_error: bool,
}

const HUB_PORTS: usize = 4;
/// The root port index the simulated hub is on.
const HUB_ROOT: usize = 1;
/// The root port index of the second hub.
const HUB2_ROOT: usize = 3;

/// One device slot: where its device is and its two rings.
#[derive(Default)]
struct Dev {
    used: bool,
    root: usize,
    route: u32,
    ep0: Ring,
    intr: Ring,
    intr_dci: u8,
    pending: Option<(u64, u64, u32)>,
    setup: Option<(u64, [u8; 8])>,
    data: Option<(u64, u64, u32)>,
    /// A disk's bulk-OUT ring (its bulk-IN ring is `intr`).
    out: Ring,
    out_dci: u8,
}

fn slot_context(ictx: usize, csz: usize) -> [u32; 3] {
    [0, 4, 8].map(|o| rd32(ictx + csz + o))
}

impl Sim {
    fn new(f: Faults) -> Self {
        let speed = if f.full_speed_mps0.is_some() { 1 } else { 3 };
        let mut s = Sim::default();
        if !f.no_device {
            s.portsc[KBD_PORT - 1] = 1 | 1 << 9 | speed << 10;
        }
        if let Some(speed) = f.hub {
            s.portsc[HUB_ROOT] = 1 | 1 << 9 | speed << 10;
        }
        if f.second_hub {
            s.portsc[HUB2_ROOT] = 1 | 1 << 9 | 1 << 10;
        }
        for (at, _) in &f.bad {
            if let Where::Root(i) = *at {
                s.portsc[i] = 1 | 1 << 9 | 3 << 10;
            }
        }
        s.f = f;
        s
    }

    fn csz(&self) -> usize {
        if self.f.csz64 {
            64
        } else {
            32
        }
    }

    fn event(&mut self, param: u64, status: u32, control: u32) {
        if !self.running || self.seg == 0 {
            return;
        }
        let t = (self.seg + 16 * self.enq as u64) as usize;
        let kind = (control >> 10) & 0x3F;
        if self.f.command_delay_ns != 0 && kind == TRB_COMMAND_COMPLETION {
            LATE.with(|l| {
                l.borrow_mut().push_back(Late {
                    due: CLOCK.with(|c| c.load(Ordering::Relaxed)) + self.f.command_delay_ns,
                    at: t as u64,
                    words: (param, status, control | self.pcs as u32),
                })
            });
        } else {
            wr64(t, param);
            wr32(t + 8, status);
            wr32(t + 12, control | self.pcs as u32);
        }
        self.enq += 1;
        if self.enq == self.seg_size {
            self.enq = 0;
            self.pcs = !self.pcs;
        }
    }

    fn port_change(&mut self, i: usize, portsc: u32) {
        let was = self.portsc[i] & 1 << 17;
        self.portsc[i] = portsc | 1 << 9 | 1 << 17;
        if was == 0 {
            let port = (i as u64 + 1) << 24;
            self.event(port, 1 << 24, TRB_PORT_STATUS_CHANGE << 10);
        }
    }

    fn plug(&mut self, i: usize) {
        self.port_change(i, 1 | 3 << 10);
    }

    fn unplug(&mut self, i: usize) {
        for d in self.dev.iter_mut().filter(|d| d.used && d.root == i) {
            d.pending = None;
            self.reports.clear();
        }
        self.port_change(i, 0);
    }

    /// The slot of the hub, and of the device behind it, if enabled.
    fn slot_at(&self, hub: bool) -> Option<usize> {
        (1..8).find(|&n| self.dev[n].used && self.is_hub(n) == hub && !self.is_mouse(n))
    }

    fn is_hub(&self, n: usize) -> bool {
        let hub_here = (self.f.hub.is_some() && self.dev[n].root == HUB_ROOT)
            || (self.f.second_hub && self.dev[n].root == HUB2_ROOT);
        hub_here && self.dev[n].route == 0
    }

    /// Something plugged into hub port `p` (1-based) with these `wPortStatus` speed bits.
    fn plug_child(&mut self, p: usize, speed_bits: u16) {
        self.hub_ports[p - 1].0 = 1 | 1 << 8 | speed_bits;
        self.hub_ports[p - 1].1 |= 1;
        self.hub_deliver();
    }

    /// The ports of the hub on root port index `root`.
    fn ports_of(&mut self, root: usize) -> &mut [(u16, u16); HUB_PORTS] {
        if root == HUB2_ROOT {
            &mut self.hub2_ports
        } else {
            &mut self.hub_ports
        }
    }

    fn unplug_child(&mut self, p: usize) {
        for d in self
            .dev
            .iter_mut()
            .filter(|d| d.used && d.route == p as u32)
        {
            d.pending = None;
            self.reports.clear();
        }
        self.hub_ports[p - 1].0 = 1 << 8;
        self.hub_ports[p - 1].1 |= 1;
        self.hub_deliver();
    }

    fn hub_deliver(&mut self) {
        let Some(n) = self.slot_at(true) else {
            return;
        };
        let ports = *self.ports_of(self.dev[n].root);
        let d = &mut self.dev[n];
        if d.pending.is_none() {
            if let Some((at, param, status, _)) = d.intr.next() {
                d.pending = Some((at, param, status & 0x1FFFF));
            }
        }
        let bitmap = (0..HUB_PORTS)
            .filter(|&i| ports[i].1 != 0)
            .fold(0u8, |b, i| b | 1 << (i + 1));
        if bitmap == 0 {
            return;
        }
        if let Some((at, buf, len)) = self.dev[n].pending.take() {
            unsafe { (buf as usize as *mut u8).write_volatile(bitmap) };
            let dci = self.dev[n].intr_dci;
            self.xfer_event(n, at, len - 1, CC_SUCCESS, dci);
        }
    }

    /// The hub's answer to a request, `None` for a stall.
    fn hub_request(&mut self, root: usize, req: [u8; 8]) -> Option<Vec<u8>> {
        if self.f.hub_stalls || (root == HUB2_ROOT && self.f.second_hub_stalls) {
            return None;
        }
        let value = u16::from_le_bytes([req[2], req[3]]);
        let port = req[4] as usize;
        if let Some(r) = self.f.press_during_hub_request.take() {
            self.reports.push_back(r);
            self.deliver();
        }
        match (req[0], req[1]) {
            // Think time 16 FS bit times (wHubCharacteristics bits 6:5 = 2).
            (0xA0, 6) => Some(
                self.f
                    .hub_desc
                    .clone()
                    .unwrap_or_else(|| vec![9, 0x29, HUB_PORTS as u8, 0x40, 0, 1, 0, 0, 0xFF]),
            ),
            (0xA0, 0) => Some(vec![0; 4]),
            (0xA3, 0) => {
                let (status, change) = self.ports_of(root)[port - 1];
                let mut v = [status.to_le_bytes(), change.to_le_bytes()].concat();
                if self.f.short_hub_status {
                    v.truncate(2);
                }
                Some(v)
            }
            (0x23, 3) => {
                let child = Where::Child(port as u32);
                let hangs = self.f.hub_reset_hangs
                    || self.f.bad.contains(&(child, Bad::Silent(Step::PortReset)));
                let p = &mut self.ports_of(root)[port - 1];
                if value == 4 && p.0 & 1 != 0 && !hangs {
                    p.0 |= 2;
                    p.1 |= 1 << 4;
                }
                Some(vec![])
            }
            (0x23, 1) => {
                self.ports_of(root)[port - 1].1 &= !(1 << (value - 16));
                Some(vec![])
            }
            _ => None,
        }
    }

    fn device_desc(&self, class: u8) -> Vec<u8> {
        let mps0 = self.f.full_speed_mps0.unwrap_or(64);
        let mut d = vec![
            18, 1, 0x00, 0x02, class, 0, 0, mps0, 0x27, 0x06, 0x01, 0x00, 0, 0, 1, 2, 3, 1,
        ];
        if self.f.short_device_desc {
            d.truncate(10);
        }
        d
    }

    fn is_mouse(&self, n: usize) -> bool {
        let d = &self.dev[n];
        (d.route == 0 && self.f.mouse_port == Some(d.root)) || self.f.mouse_child == Some(d.route)
    }

    fn deliver_mouse(&mut self) {
        let Some(n) = (1..8).find(|&n| self.dev[n].used && self.is_mouse(n)) else {
            return;
        };
        let d = &mut self.dev[n];
        if d.pending.is_none() {
            if let Some((at, param, status, _control)) = d.intr.next() {
                d.pending = Some((at, param, status & 0x1FFFF));
            }
        }
        if let Some((at, buf, len)) = d.pending {
            let Some(r) = self.mouse_reports.pop_front() else {
                return;
            };
            self.dev[n].pending = None;
            for (i, b) in r.iter().enumerate() {
                unsafe { ((buf as usize + i) as *mut u8).write_volatile(*b) };
            }
            let dci = self.dev[n].intr_dci;
            self.xfer_event(n, at, len - r.len() as u32, CC_SHORT_PACKET, dci);
        }
    }

    fn config_desc(&self, hub: bool, mouse: bool) -> Vec<u8> {
        if hub {
            return vec![
                9, 2, 25, 0, 1, 1, 0, 0xE0, 0, 9, 4, 0, 0, 1, 9, 0, 0, 0, 7, 5, 0x81, 3, 2, 0, 12,
            ];
        }
        let protocol = match () {
            _ if mouse || self.f.mouse => 2,
            _ if self.f.not_boot => 0,
            _ => 1,
        };
        let mut c = vec![9, 2, 0, 0, 1, 1, 0, 0xA0, 50];
        c.extend_from_slice(&[9, 4, 0, 0, 1, 3, 1, protocol, 0]);
        c.extend_from_slice(&[9, 0x21, 0x11, 0x01, 0, 1, 0x22, 63, 0]);
        c.extend_from_slice(&[7, 5, 0x81, 3, 8, 0, 7]);
        let total = c.len() as u16;
        c[2..4].copy_from_slice(&total.to_le_bytes());
        c
    }

    fn bad_of(&self, n: usize) -> Option<&Bad> {
        let d = &self.dev[n];
        let here = if d.route == 0 {
            Where::Root(d.root)
        } else {
            Where::Child(d.route)
        };
        self.f.bad.iter().find(|b| b.0 == here).map(|b| &b.1)
    }

    fn leave(&mut self, n: usize) {
        match self.dev[n].route {
            0 => self.unplug(self.dev[n].root),
            p => self.unplug_child(p as usize),
        }
    }

    fn reset_itself(&mut self, n: usize) {
        if self.dev[n].route == 0 {
            let i = self.dev[n].root;
            self.port_change(i, 1 | 3 << 10);
        }
    }

    fn abort(&mut self) {
        if self.f.cmd_dead {
            return;
        }
        // Nothing executing: nothing is aborted and no Command Ring Stopped event is promised.
        let Some(at) = self.stuck.take() else {
            return;
        };
        self.event(at, 25 << 24, TRB_COMMAND_COMPLETION << 10);
        self.event(0, 24 << 24, TRB_COMMAND_COMPLETION << 10);
    }

    fn command(&mut self) {
        while self.stuck.is_none() {
            let Some((at, param, _status, control)) = self.cmd.next() else {
                return;
            };
            let kind = (control >> 10) & 0x3F;
            self.commands.push(kind);
            let csz = self.csz();
            let mut code = 1u8;
            let mut slot = (control >> 24) as u8;
            let n = slot as usize;
            match kind {
                TRB_ENABLE_SLOT => {
                    // SLOTS_WANT in the driver: a slot never given back runs out.
                    if self.slots >= 8 {
                        code = 9;
                    } else {
                        self.slots += 1;
                        let n = (1..8).find(|&n| !self.dev[n].used).unwrap();
                        self.dev[n] = Dev {
                            used: true,
                            ..Dev::default()
                        };
                        slot = n as u8;
                    }
                }
                TRB_DISABLE_SLOT => {
                    if self.slots == 0 {
                        code = 11;
                    } else {
                        self.slots -= 1;
                        self.dev[n] = Dev::default();
                    }
                }
                TRB_ADDRESS_DEVICE => {
                    let ictx = param as usize;
                    let ctx = slot_context(ictx, csz);
                    self.addressed.push(ctx);
                    self.dev[n].root = (ctx[1] >> 16 & 0xFF) as usize - 1;
                    self.dev[n].route = ctx[0] & 0xF_FFFF;
                    if rd32(ictx + 4) != 0b11 {
                        code = 5;
                    } else {
                        let ep0 = ictx + 2 * csz;
                        let dq = rd64(ep0 + 8);
                        self.dev[n].ep0 = Ring {
                            deq: dq & !0xF,
                            ccs: dq & 1 != 0,
                        };
                        self.mps0 = (rd32(ep0 + 4) >> 16) as u16;
                        let octx = rd64(self.dcbaa as usize + 8 * n) as usize;
                        if !self.f.state_lie {
                            wr32(octx + 12, 2 << 27 | 1);
                        }
                    }
                }
                TRB_EVALUATE_CTX => {
                    let ictx = param as usize;
                    self.mps0 = (rd32(ictx + 2 * csz + 4) >> 16) as u16;
                }
                TRB_RESET_ENDPOINT | TRB_STOP_ENDPOINT | TRB_SET_TR_DEQUEUE => {
                    code = self.endpoint_command(n, kind, (control >> 16) as u8 & 0x1F, param);
                }
                TRB_CONFIGURE_EP if self.is_stick(n) => {
                    let ictx = param as usize;
                    let octx = rd64(self.dcbaa as usize + 8 * n) as usize;
                    for dci in 2..32usize {
                        if rd32(ictx + 4) & 1 << dci == 0 {
                            continue;
                        }
                        let ep = ictx + (dci + 1) * csz;
                        let dq = rd64(ep + 8);
                        let ring = Ring {
                            deq: dq & !0xF,
                            ccs: dq & 1 != 0,
                        };
                        match (rd32(ep + 4) >> 3) & 7 {
                            6 => (self.dev[n].intr, self.dev[n].intr_dci) = (ring, dci as u8),
                            2 => (self.dev[n].out, self.dev[n].out_dci) = (ring, dci as u8),
                            _ => code = 5,
                        }
                        wr32(octx + dci * csz, 1);
                    }
                }
                TRB_CONFIGURE_EP => {
                    let ictx = param as usize;
                    let add = rd32(ictx + 4);
                    let dci = 31 - add.leading_zeros();
                    if add & 1 == 0 || dci < 2 {
                        code = 5;
                    } else {
                        let ep = ictx + (dci as usize + 1) * csz;
                        let dq = rd64(ep + 8);
                        self.configured.push(slot_context(ictx, csz));
                        self.dev[n].intr = Ring {
                            deq: dq & !0xF,
                            ccs: dq & 1 != 0,
                        };
                        self.dev[n].intr_dci = dci as u8;
                        let octx = rd64(self.dcbaa as usize + 8 * n) as usize;
                        wr32(octx + dci as usize * csz, 1);
                    }
                }
                _ => code = 5,
            }
            if self.f.cmd_dead {
                self.stuck = Some(at);
                return;
            }
            self.host_error |= self.f.dies_at_endpoint && kind == TRB_CONFIGURE_EP;
            let step = match kind {
                TRB_ADDRESS_DEVICE => Some(Step::Address),
                TRB_CONFIGURE_EP => Some(Step::Endpoint),
                _ => None,
            };
            if let Some(step) = step {
                match self.bad_of(n).cloned() {
                    Some(Bad::Silent(s)) if s == step => {
                        self.stuck = Some(at);
                        return;
                    }
                    Some(Bad::Stall(s)) if s == step => code = 4,
                    Some(Bad::Leave(s)) if s == step => {
                        self.leave(n);
                        code = 4;
                    }
                    Some(Bad::Reset(s)) if s == step => {
                        self.reset_itself(n);
                        code = 4;
                    }
                    _ => {}
                }
            }
            if self.f.unplug_on_command == Some(kind) {
                self.f.unplug_on_command = None;
                self.unplug(self.dev[n.max(slot as usize)].root);
                code = 4;
                // A command that fails enables nothing.
                if kind == TRB_ENABLE_SLOT {
                    self.slots -= 1;
                    self.dev[slot as usize] = Dev::default();
                }
            }
            if let Some((k, c)) = self.f.cmd_code {
                if k == kind {
                    code = c;
                }
            }
            let ptr = if self.f.cmd_ptr_lie { at + 16 } else { at };
            self.event(
                ptr,
                (code as u32) << 24,
                TRB_COMMAND_COMPLETION << 10 | (slot as u32) << 24,
            );
        }
    }

    fn xfer_event(&mut self, n: usize, ptr: u64, residual: u32, code: u8, dci: u8) {
        let slot = n as u8 + if self.f.xfer_slot_lie { 1 } else { 0 };
        self.event(
            ptr,
            (code as u32) << 24 | residual,
            TRB_TRANSFER_EVENT << 10 | (dci as u32) << 16 | (slot as u32) << 24,
        );
    }

    fn control(&mut self, n: usize) {
        while let Some((at, param, status, control)) = self.dev[n].ep0.next() {
            match (control >> 10) & 0x3F {
                TRB_SETUP => {
                    self.dev[n].setup = Some((at, param.to_le_bytes()));
                    self.dev[n].data = None;
                }
                TRB_DATA => self.dev[n].data = Some((at, param, status & 0x1FFFF)),
                TRB_STATUS => {
                    match self.f.unplug_after_transfers {
                        Some(0) => {
                            self.f.unplug_after_transfers = None;
                            self.unplug(self.dev[n].root);
                            return;
                        }
                        Some(n) => self.f.unplug_after_transfers = Some(n - 1),
                        None => {}
                    }
                    let Some((s_at, req)) = self.dev[n].setup.take() else {
                        continue;
                    };
                    let (rt, rq) = (req[0], req[1]);
                    let value = u16::from_le_bytes([req[2], req[3]]);
                    let hub = self.is_hub(n);
                    if hub && rt & 0x60 == 0x20 {
                        self.f.hub_silent |=
                            self.f.hub_silent_from_reset && (rt, rq, value) == (0x23, 3, 4);
                        if self.f.hub_silent {
                            self.dev[n].data = None;
                            continue;
                        }
                    }
                    let behind = self.dev[n].route != 0;
                    let len = u16::from_le_bytes([req[6], req[7]]);
                    let step = match (rt, rq, value >> 8) {
                        (0x80, 6, 1) if len == 8 => Some(Step::Desc8),
                        (0x80, 6, 1) => Some(Step::Device),
                        (0x80, 6, 2) if len == 9 => Some(Step::ConfigHead),
                        (0x80, 6, 2) => Some(Step::Config),
                        (0x00, 9, _) => Some(Step::SetConfig),
                        (0x21, 0x0B, _) => Some(Step::SetProtocol),
                        _ => None,
                    };
                    let mut says = None;
                    match (self.bad_of(n).cloned(), step) {
                        (Some(Bad::Silent(s)), Some(now)) if s == now => {
                            self.dev[n].data = None;
                            continue;
                        }
                        (Some(Bad::Stall(s)), Some(now)) if s == now => {
                            self.xfer_event(n, s_at, 0, CC_STALL, 1);
                            continue;
                        }
                        (Some(Bad::Leave(s)), Some(now)) if s == now => {
                            self.leave(n);
                            return;
                        }
                        (Some(Bad::Reset(s)), Some(now)) if s == now => {
                            self.reset_itself(n);
                            self.xfer_event(n, s_at, 0, 4, 1);
                            continue;
                        }
                        (Some(Bad::Says(s, bytes)), Some(now)) if s == now => says = Some(bytes),
                        _ => {}
                    }
                    // A disk that is gone answers nothing.
                    if self.is_stick(n) && self.stick.gone {
                        self.dev[n].data = None;
                        continue;
                    }
                    let reply: Option<Vec<u8>> = match (rt, rq) {
                        (0x80, 6) => match value >> 8 {
                            1 => {
                                Some(self.device_desc(if hub || (behind && self.f.child_is_hub) {
                                    9
                                } else {
                                    0
                                }))
                            }
                            2 if self.is_stick(n) => Some(stick_config()),
                            2 => Some(self.config_desc(hub, self.is_mouse(n))),
                            _ => None,
                        },
                        (0x00, 9) => {
                            self.config_value = value as u8;
                            Some(vec![])
                        }
                        (0x21, 0x0B) if !self.f.stall_set_protocol => {
                            self.protocol = Some(value);
                            Some(vec![])
                        }
                        (0x02, 1) => {
                            self.stick.halted[(req[4] >> 7) as usize] = false;
                            Some(vec![])
                        }
                        (0x21, 0xFF) if self.stick.lie != Some(Lie::Dead) => {
                            // Data still queued arrives now: a driver that left it queued sees it.
                            if let Some((d, ptr, _, len)) = self.stick.pending.take() {
                                self.xfer_event(n, ptr, len, CC_SHORT_PACKET, d);
                            }
                            self.stick.phases.clear();
                            self.stick.expect_out = None;
                            self.stick.resets += 1;
                            Some(vec![])
                        }
                        _ if hub => self.hub_request(self.dev[n].root, req),
                        _ => None,
                    };
                    let Some(reply) = says.or(reply) else {
                        self.xfer_event(n, s_at, 0, CC_STALL, 1);
                        continue;
                    };
                    if let Some((d_at, buf, len)) = self.dev[n].data.take() {
                        let m = reply.len().min(len as usize);
                        for (i, b) in reply[..m].iter().enumerate() {
                            unsafe { ((buf as usize + i) as *mut u8).write_volatile(*b) };
                        }
                        let code = if m < len as usize {
                            CC_SHORT_PACKET
                        } else {
                            CC_SUCCESS
                        };
                        self.xfer_event(n, d_at, len - m as u32, code, 1);
                    }
                    self.xfer_event(n, at, 0, CC_SUCCESS, 1);
                }
                _ => {}
            }
        }
    }

    fn deliver(&mut self) {
        let Some(n) = self.slot_at(false) else {
            return;
        };
        let d = &mut self.dev[n];
        if d.pending.is_none() {
            if let Some((at, param, status, _control)) = d.intr.next() {
                d.pending = Some((at, param, status & 0x1FFFF));
            }
        }
        if let (Some((at, buf, len)), Some(r)) = (d.pending, self.reports.front().copied()) {
            self.reports.pop_front();
            self.dev[n].pending = None;
            for (i, b) in r.iter().enumerate() {
                unsafe { ((buf as usize + i) as *mut u8).write_volatile(*b) };
            }
            let dci = self.dev[n].intr_dci;
            self.xfer_event(n, at, len - 8, CC_SUCCESS, dci);
        }
    }
}

/// Named ways the simulated disk misbehaves. All but the probe ones strike READ(10) only.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Lie {
    Signature,
    Tag,
    Residue,
    PhaseStatus,
    ShortCsw,
    ShortData,
    /// The command fails with this sense key.
    Fails(u8),
    StallData,
    StallStatusOnce,
    StallCommand,
    /// The data never comes.
    Hang,
    /// The data arrives while the endpoint is being stopped.
    Late,
    /// The data never comes and the class reset is not answered either.
    Dead,
    UnplugOnRead,
    /// Pulled from its hub port in the middle of a read.
    PulledOnRead,
    /// The command wrapper is not taken whole.
    ShortCommand,
    // Told at probe.
    NotDisk,
    BlockBytes(u32),
    LastLba(u32),
    NeverReady,
    ShortInquiry,
    Mute,
}

enum Phase {
    Data(Vec<u8>),
    Status(Vec<u8>),
    Stall,
    Hang,
}

/// A disk of 512-byte blocks behind the Bulk-Only Transport.
struct Disk {
    bytes: Vec<u8>,
    lie: Option<Lie>,
    phases: VecDeque<Phase>,
    /// A WRITE's place and tag while its data is awaited.
    expect_out: Option<(usize, u32)>,
    /// A bulk TRB taken and not answered: (dci, address, buffer, length).
    pending: Option<(u8, u64, u64, u32)>,
    /// The device's own halt, OUT then IN.
    halted: [bool; 2],
    sense: u8,
    /// The unit attention every disk reports after a reset.
    attention: bool,
    resets: u32,
    opcodes: Vec<u8>,
    gone: bool,
}

impl Default for Disk {
    fn default() -> Self {
        Disk {
            bytes: (0..DISK_BYTES).map(|i| (i / 512 + i % 251) as u8).collect(),
            lie: None,
            phases: VecDeque::new(),
            expect_out: None,
            pending: None,
            halted: [false; 2],
            sense: 0,
            attention: true,
            resets: 0,
            opcodes: vec![],
            gone: false,
        }
    }
}

const DISK_BYTES: usize = 64 * 512;

fn stick_config() -> Vec<u8> {
    vec![
        9, 2, 32, 0, 1, 1, 0, 0x80, 50, // configuration
        9, 4, 0, 0, 2, 8, 6, 0x50, 0, // SCSI, Bulk-Only
        7, 5, 0x81, 2, 0, 2, 0, // bulk IN, 512
        7, 5, 0x02, 2, 0, 2, 0, // bulk OUT, 512
    ]
}

impl Sim {
    fn is_stick(&self, n: usize) -> bool {
        let d = &self.dev[n];
        d.used
            && ((d.route == 0 && self.f.stick_port == Some(d.root))
                || (d.route != 0 && self.f.stick_child == Some(d.route)))
    }

    fn ep_state(&self, n: usize, dci: u8) -> usize {
        rd64(self.dcbaa as usize + 8 * n) as usize + dci as usize * self.csz()
    }

    fn endpoint_command(&mut self, n: usize, kind: u32, dci: u8, param: u64) -> u8 {
        let at = self.ep_state(n, dci);
        let state = rd32(at) & 7;
        match kind {
            TRB_RESET_ENDPOINT if state == 2 => wr32(at, 3),
            TRB_STOP_ENDPOINT if state == 1 => {
                if let Some((d, ptr, _, len)) = self.stick.pending.filter(|p| p.0 == dci) {
                    self.stick.pending = None;
                    if self.stick.lie == Some(Lie::Late) {
                        self.xfer_event(n, ptr, len - 16, CC_SHORT_PACKET, d);
                    } else {
                        self.xfer_event(n, ptr, len, 26, d);
                    }
                }
                wr32(at, 3);
            }
            TRB_SET_TR_DEQUEUE if state == 3 => {
                let ring = Ring {
                    deq: param & !0xF,
                    ccs: param & 1 != 0,
                };
                if dci == self.dev[n].intr_dci {
                    self.dev[n].intr = ring;
                } else {
                    self.dev[n].out = ring;
                }
            }
            _ => return 19,
        }
        1
    }

    fn stick_doorbell(&mut self, n: usize, dci: u8) {
        let at = self.ep_state(n, dci);
        match rd32(at) & 7 {
            2 => return,
            3 => wr32(at, 1),
            _ => {}
        }
        let is_in = dci == self.dev[n].intr_dci;
        if self.stick.pending.is_some()
            || self.stick.gone
            || self.f.stick_port.is_some_and(|p| self.portsc[p] & 1 == 0)
        {
            return;
        }
        let ring = if is_in {
            &mut self.dev[n].intr
        } else {
            &mut self.dev[n].out
        };
        let Some((ptr, buf, status, _)) = ring.next() else {
            return;
        };
        let len = status & 0x1FFFF;
        if self.stick.halted[is_in as usize] {
            return self.stall(n, dci, ptr, len, is_in);
        }
        if !is_in {
            let data: Vec<u8> = (0..len as usize)
                .map(|i| unsafe { ((buf as usize + i) as *const u8).read_volatile() })
                .collect();
            if let Some((start, tag)) = self.stick.expect_out.take() {
                self.stick.bytes[start..start + data.len()].copy_from_slice(&data);
                self.stick.phases.push_back(Phase::Status(csw(tag, 0, 0)));
            } else if self.stick.lie == Some(Lie::StallCommand) {
                self.stick.lie = None;
                return self.stall(n, dci, ptr, len, is_in);
            } else {
                assert_eq!(data.len(), 31, "a command wrapper");
                self.stick_command(&data);
            }
            let left = (self.stick.lie == Some(Lie::ShortCommand)) as u32;
            return self.xfer_event(n, ptr, left, CC_SUCCESS, dci);
        }
        match self.stick.phases.pop_front() {
            Some(Phase::Data(d) | Phase::Status(d)) => {
                let m = d.len().min(len as usize);
                for (i, b) in d[..m].iter().enumerate() {
                    unsafe { ((buf as usize + i) as *mut u8).write_volatile(*b) };
                }
                let code = if m < len as usize {
                    CC_SHORT_PACKET
                } else {
                    CC_SUCCESS
                };
                self.xfer_event(n, ptr, len - m as u32, code, dci);
            }
            Some(Phase::Stall) => self.stall(n, dci, ptr, len, is_in),
            Some(Phase::Hang) | None => self.stick.pending = Some((dci, ptr, buf, len)),
        }
    }

    fn stall(&mut self, n: usize, dci: u8, ptr: u64, len: u32, is_in: bool) {
        self.stick.halted[is_in as usize] = true;
        wr32(self.ep_state(n, dci), 2);
        self.xfer_event(n, ptr, len, CC_STALL, dci);
    }

    fn stick_command(&mut self, cbw: &[u8]) {
        let word = |i: usize| u32::from_le_bytes(cbw[i..i + 4].try_into().unwrap());
        assert_eq!(word(0), 0x4342_5355);
        let (tag, len, cdb) = (word(4), word(8), &cbw[15..]);
        let lie = self.stick.lie;
        self.stick.opcodes.push(cdb[0]);
        if lie == Some(Lie::Mute) {
            return;
        }
        let lba = u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as usize;
        let (data, status) = match cdb[0] {
            0x12 => {
                let mut d = vec![0u8; 36];
                d[0] = if lie == Some(Lie::NotDisk) { 5 } else { 0 };
                d[8..16].copy_from_slice(b"QEMU\x1b[2J");
                d[16..32].copy_from_slice(b"HARDDISK        ");
                if lie == Some(Lie::ShortInquiry) {
                    d.truncate(20);
                }
                (d, 0)
            }
            0x00 => {
                let attention = std::mem::take(&mut self.stick.attention);
                let bad = attention || lie == Some(Lie::NeverReady);
                self.stick.sense = if bad { 6 } else { 0 };
                (vec![], bad as u8)
            }
            0x03 => {
                let mut d = vec![0u8; 18];
                (d[0], d[2]) = (0x70, self.stick.sense);
                (d, 0)
            }
            0x25 => {
                let last = match lie {
                    Some(Lie::LastLba(l)) => l,
                    _ => (DISK_BYTES / 512 - 1) as u32,
                };
                let bytes = match lie {
                    Some(Lie::BlockBytes(b)) => b,
                    _ => 512,
                };
                ([last.to_be_bytes(), bytes.to_be_bytes()].concat(), 0)
            }
            0x28 => return self.stick_read(tag, len, lba * 512),
            0x2A => {
                assert_eq!(len, 4096);
                self.stick.expect_out = Some((lba * 512, tag));
                return;
            }
            0x35 => (vec![], 0),
            other => panic!("unexpected SCSI command {other:#x}"),
        };
        let residue = len - data.len() as u32;
        if len > 0 {
            self.stick.phases.push_back(Phase::Data(data));
        }
        self.stick
            .phases
            .push_back(Phase::Status(csw(tag, residue, status)));
    }

    fn stick_read(&mut self, tag: u32, len: u32, start: usize) {
        let data = self.stick.bytes[start..start + len as usize].to_vec();
        let mut status = csw(tag, 0, 0);
        let mut data = Phase::Data(data);
        match self.stick.lie {
            Some(Lie::Signature) => status[0] ^= 1,
            Some(Lie::Tag) => status[4] ^= 1,
            Some(Lie::Residue) => status = csw(tag, len + 1, 0),
            Some(Lie::PhaseStatus) => status[12] = 2,
            Some(Lie::ShortCsw) => status.truncate(12),
            Some(Lie::ShortData) => data = Phase::Data(vec![0; 100]),
            Some(Lie::Fails(key)) => {
                self.stick.sense = key;
                (data, status) = (Phase::Data(vec![]), csw(tag, len, 1));
            }
            Some(Lie::StallData) => (data, status) = (Phase::Stall, csw(tag, len, 0)),
            Some(Lie::Hang | Lie::Late | Lie::Dead) => data = Phase::Hang,
            Some(Lie::PulledOnRead) => {
                self.stick.gone = true;
                return self.unplug_child(self.f.stick_child.unwrap() as usize);
            }
            Some(Lie::UnplugOnRead) => {
                let p = self.f.stick_port.unwrap();
                return self.unplug(p);
            }
            _ => {}
        }
        self.stick.phases.push_back(data);
        if self.stick.lie == Some(Lie::StallStatusOnce) {
            self.stick.lie = None;
            self.stick.phases.push_back(Phase::Stall);
        }
        self.stick.phases.push_back(Phase::Status(status));
    }
}

fn csw(tag: u32, residue: u32, status: u8) -> Vec<u8> {
    let mut c = 0x5342_5355u32.to_le_bytes().to_vec();
    c.extend(tag.to_le_bytes());
    c.extend(residue.to_le_bytes());
    c.push(status);
    c
}

#[derive(Clone)]
struct SimRegs(Rc<RefCell<Sim>>);

impl NvmeRegs for SimRegs {
    fn r32(&self, off: usize) -> u32 {
        let s = self.0.borrow();
        let op = off.wrapping_sub(CAPLEN);
        match off {
            0x00 => CAPLEN as u32 | 0x0100 << 16,
            0x04 => 64 | 1 << 8 | (PORTS as u32) << 24,
            0x08 => (s.f.scratchpads >> 5) << 21 | (s.f.scratchpads & 0x1F) << 27,
            0x10 => 1 | (s.f.csz64 as u32) << 2,
            0x14 => DB as u32,
            0x18 => RTS as u32,
            _ if op == 0x00 => (s.in_reset as u32) << 1 | s.running as u32,
            _ if op == 0x18 => (s.running as u32) << 3,
            _ if op == 0x04 => !s.running as u32 | (s.host_error as u32) << 2,
            _ if op == 0x08 => {
                if s.f.page_8k {
                    2
                } else {
                    1
                }
            }
            _ if op == 0x38 => s.config,
            _ if (0x400..0x400 + 0x10 * PORTS).contains(&op) && op.is_multiple_of(0x10) => {
                s.portsc[(op - 0x400) / 0x10]
            }
            _ => 0,
        }
    }

    fn w32(&self, off: usize, v: u32) {
        let mut s = self.0.borrow_mut();
        let op = off.wrapping_sub(CAPLEN);
        match off {
            _ if op == 0x00 => {
                if v & 2 != 0 {
                    s.running = false;
                    s.in_reset = s.f.never_leaves_reset;
                    s.seg = 0;
                    s.dev.iter_mut().for_each(|d| d.pending = None);
                } else {
                    s.running = v & 1 != 0;
                }
            }
            _ if op == 0x18 && v & 4 != 0 && s.running => s.abort(),
            _ if op == 0x18 => s.crcr_lo = v,
            _ if op == 0x1C => {
                let base = (v as u64) << 32 | (s.crcr_lo as u64 & !0x3F);
                s.cmd = Ring {
                    deq: base,
                    ccs: s.crcr_lo & 1 != 0,
                };
            }
            _ if op == 0x30 => s.dcbaa = (s.dcbaa & !0xFFFF_FFFF) | v as u64,
            _ if op == 0x34 => s.dcbaa = (s.dcbaa & 0xFFFF_FFFF) | (v as u64) << 32,
            _ if op == 0x38 => s.config = v,
            _ if (0x400..0x400 + 0x10 * PORTS).contains(&op) && op.is_multiple_of(0x10) => {
                let i = (op - 0x400) / 0x10;
                if v & (1 << 4) != 0 {
                    let silent =
                        s.f.bad
                            .contains(&(Where::Root(i), Bad::Silent(Step::PortReset)));
                    if s.portsc[i] & 1 != 0 && !silent {
                        s.portsc[i] |= 1 << 1 | 1 << 21;
                        // A reset hub reports whatever is on its ports anew.
                        if s.f.hub.is_some() && i == HUB_ROOT {
                            for p in s.hub_ports.iter_mut().filter(|p| p.0 & 1 != 0) {
                                p.0 &= !2;
                                p.1 = 1;
                            }
                        }
                        let port = (i as u64 + 1) << 24;
                        s.event(port, 1 << 24, TRB_PORT_STATUS_CHANGE << 10);
                    }
                } else {
                    s.portsc[i] &= !(v & (0x7F << 17));
                }
            }
            x if x == RTS + 0x28 => s.erstsz = v,
            x if x == RTS + 0x30 => s.erstba = (s.erstba & !0xFFFF_FFFF) | v as u64,
            x if x == RTS + 0x34 => {
                s.erstba = (s.erstba & 0xFFFF_FFFF) | (v as u64) << 32;
                let e = s.erstba as usize;
                s.seg = rd64(e);
                s.seg_size = rd32(e + 8);
                s.enq = 0;
                s.pcs = true;
                assert_eq!(s.erstsz, 1, "one segment programmed before ERSTBA");
            }
            x if x == DB => s.command(),
            x if x > DB && x < DB + 32 => {
                let n = (x - DB) / 4;
                if v == 1 {
                    s.control(n);
                } else if s.is_stick(n) {
                    s.stick_doorbell(n, v as u8);
                } else if v as u8 == s.dev[n].intr_dci {
                    if s.is_mouse(n) {
                        s.deliver_mouse();
                    } else if s.is_hub(n) {
                        s.hub_deliver();
                    } else {
                        s.deliver();
                    }
                }
            }
            _ => {}
        }
    }
}

impl SimRegs {
    fn new(f: Faults) -> Self {
        SimRegs(Rc::new(RefCell::new(Sim::new(f))))
    }
    fn press(&self, r: [u8; 8]) {
        let mut s = self.0.borrow_mut();
        s.reports.push_back(r);
        s.deliver();
    }
}

impl SimRegs {
    fn mouse(&self, r: &[u8]) {
        let mut s = self.0.borrow_mut();
        s.mouse_reports.push_back(r.to_vec());
        s.deliver_mouse();
    }
}

type Driver = Xhci<HostHal, SimRegs>;

fn up(f: Faults) -> (Driver, SimRegs) {
    let regs = SimRegs::new(f);
    let (x, _r) = unsafe { Driver::init(regs.clone(), MAP_LEN) }.expect("controller up");
    (x, regs)
}

fn keyboard(x: &mut Driver) -> kernel_core::xhci::Keyboard {
    unsafe {
        let mut dev = x.address(KBD_PORT as u8).expect("addressed");
        let desc = x.find_boot_keyboard(&mut dev).expect("keyboard found");
        x.configure_keyboard(dev, desc).expect("configured")
    }
}

#[test]
fn the_boot_suite_passes_over_a_healthy_controller_and_leaves_it_halted() {
    let regs = SimRegs::new(Faults::default());
    let mut names = vec![];
    let n = unsafe {
        device_suite::<HostHal, _, _>(regs.clone(), MAP_LEN, &mut |i, ok, name: &str| {
            assert!(ok, "invariant {i} failed: {name}");
            names.push(name.to_string());
        })
    }
    .expect("every invariant holds");
    assert_eq!(
        n, 7,
        "the suite's invariant count changed - update both VM gates"
    );
    assert_eq!(names.len(), 7);
    let s = regs.0.borrow();
    assert!(!s.running, "the suite leaves the controller halted");
    assert_eq!(s.config_value, 1);
    assert_eq!(s.protocol, Some(0), "boot protocol selected");
    assert_eq!(
        s.commands,
        [TRB_ENABLE_SLOT, TRB_ADDRESS_DEVICE, TRB_CONFIGURE_EP],
        "a high-speed device needs no Evaluate Context"
    );
}

#[test]
fn a_controller_with_nothing_connected_is_a_named_skip() {
    let regs = SimRegs::new(Faults {
        no_device: true,
        ..Default::default()
    });
    let n =
        unsafe { device_suite::<HostHal, _, _>(regs, MAP_LEN, &mut |_, ok, _: &str| assert!(ok)) };
    assert_eq!(n, Ok(0));
}

#[test]
fn keystrokes_arrive_as_console_bytes() {
    let (mut x, regs) = up(Faults::default());
    let mut kb = keyboard(&mut x);
    assert_eq!(kb.dci, 3, "endpoint 0x81 is device context index 3");
    let mut dec = BootKeyboard::new();
    let mut typed = vec![];
    let mut feed = |r: [u8; 8], x: &mut Driver, kb: &mut kernel_core::xhci::Keyboard| {
        regs.press(r);
        let got = x.poll_report(kb).expect("report").expect("one report");
        assert_eq!(got, r);
        dec.feed(&got, &mut typed);
    };
    feed([0x02, 0, 0x04, 0, 0, 0, 0, 0], &mut x, &mut kb); // shift + a
    feed([0, 0, 0, 0, 0, 0, 0, 0], &mut x, &mut kb);
    feed([0, 0, 0x05, 0, 0, 0, 0, 0], &mut x, &mut kb); // b
    feed([0, 0, 0x05, 0x1E, 0, 0, 0, 0], &mut x, &mut kb); // b held, 1 pressed
    feed([0, 0, 0, 0, 0, 0, 0, 0], &mut x, &mut kb);
    feed([0, 0, 0x28, 0, 0, 0, 0, 0], &mut x, &mut kb); // Enter
    assert_eq!(typed, b"Ab1\r");
    assert_eq!(x.poll_report(&mut kb), Ok(None), "no keystroke, no report");
}

#[test]
fn a_rollover_report_types_nothing_and_is_counted() {
    let mut dec = BootKeyboard::new();
    let mut typed = vec![];
    dec.feed(&[0, 0, 0x04, 0, 0, 0, 0, 0], &mut typed);
    dec.feed(&[0, 0, 1, 1, 1, 1, 1, 1], &mut typed);
    dec.feed(&[0, 0, 0x04, 0x05, 0, 0, 0, 0], &mut typed);
    assert_eq!(
        typed, b"ab",
        "a held through the phantom state is not typed twice"
    );
    assert_eq!(dec.rollover_refusals(), 1);
}

#[test]
fn a_full_speed_device_with_a_larger_ep0_is_evaluated() {
    let (mut x, regs) = up(Faults {
        full_speed_mps0: Some(64),
        ..Default::default()
    });
    let dev = unsafe { x.address(KBD_PORT as u8) }.expect("addressed");
    assert_eq!(dev.max_packet0, 64);
    let s = regs.0.borrow();
    assert_eq!(s.mps0, 64);
    assert!(s.commands.contains(&TRB_EVALUATE_CTX));
}

#[test]
fn rings_wrap_through_their_link_trb() {
    let (mut x, _regs) = up(Faults::default());
    let mut dev = unsafe { x.address(KBD_PORT as u8) }.expect("addressed");
    // Each find is three control transfers of 3 TRBs: 30 finds lap the 255-TRB control ring and
    // the 128-entry event ring.
    let mut desc = None;
    for _ in 0..30 {
        desc = Some(unsafe { x.find_boot_keyboard(&mut dev) }.expect("descriptors"));
    }
    let kb = unsafe { x.configure_keyboard(dev, desc.unwrap()) };
    assert!(kb.is_ok());
}

#[test]
fn scratchpad_pages_are_provided_and_registered() {
    let (x, _regs) = up(Faults {
        scratchpads: 3,
        ..Default::default()
    });
    // dcbaa, 3 scratchpads, command ring, event ring, then five frames for each of the four banks
    // (being enumerated, hub, keyboard, mouse, stick), and the stick's bulk-OUT ring and block.
    assert_eq!(x.dma_regions(), 33);
    assert!(x.dma_gate_refuses_unregistered());
}

#[test]
fn sixty_four_byte_contexts_are_honoured() {
    let (mut x, _regs) = up(Faults {
        csz64: true,
        ..Default::default()
    });
    let kb = keyboard(&mut x);
    assert_eq!(kb.desc.interface, 0);
}

#[test]
fn a_controller_outside_the_contract_is_refused_at_init() {
    let cases: [(Faults, usize, XhciError); 4] = [
        (
            Faults {
                never_leaves_reset: true,
                ..Default::default()
            },
            MAP_LEN,
            XhciError::Timeout,
        ),
        (
            Faults {
                page_8k: true,
                ..Default::default()
            },
            MAP_LEN,
            XhciError::PageSize,
        ),
        (
            Faults {
                scratchpads: 65,
                ..Default::default()
            },
            MAP_LEN,
            XhciError::Scratchpads,
        ),
        (Faults::default(), 0x1000, XhciError::Window),
    ];
    for (f, window, want) in cases {
        let r = unsafe { Driver::init(SimRegs::new(f), window) };
        assert_eq!(r.err(), Some(want));
    }
}

#[test]
fn completions_and_transfers_that_lie_are_refused() {
    let lies: [(Faults, XhciError); 6] = [
        (
            Faults {
                cmd_ptr_lie: true,
                ..Default::default()
            },
            XhciError::Unexpected,
        ),
        (
            Faults {
                cmd_code: Some((TRB_ADDRESS_DEVICE, 17)),
                ..Default::default()
            },
            XhciError::Command(17),
        ),
        (
            Faults {
                xfer_slot_lie: true,
                ..Default::default()
            },
            XhciError::Unexpected,
        ),
        (
            Faults {
                short_device_desc: true,
                ..Default::default()
            },
            XhciError::Descriptor,
        ),
        (
            Faults {
                state_lie: true,
                ..Default::default()
            },
            XhciError::State,
        ),
        (
            Faults {
                stall_set_protocol: true,
                ..Default::default()
            },
            XhciError::Transfer(CC_STALL),
        ),
    ];
    for (f, want) in lies {
        let (mut x, _regs) = up(f);
        let got = unsafe {
            x.address(KBD_PORT as u8).and_then(|mut dev| {
                let d = x.find_boot_keyboard(&mut dev)?;
                x.configure_keyboard(dev, d).map(|_| ())
            })
        };
        assert_eq!(got.err(), Some(want));
    }
}

#[test]
fn a_mouse_is_not_taken_for_a_keyboard() {
    let (mut x, _regs) = up(Faults {
        mouse: true,
        ..Default::default()
    });
    let mut dev = unsafe { x.address(KBD_PORT as u8) }.unwrap();
    assert_eq!(
        unsafe { x.find_boot_keyboard(&mut dev) },
        Err(XhciError::NotKeyboard)
    );
}

#[test]
fn a_configuration_whose_lengths_do_not_tile_is_refused() {
    let good = SimRegs::new(Faults::default())
        .0
        .borrow()
        .config_desc(false, false);
    assert!(parse_boot_keyboard(&good).is_ok());
    let mut zero = good.clone();
    zero[9] = 0; // interface descriptor claims length 0
    assert_eq!(parse_boot_keyboard(&zero), Err(XhciError::Descriptor));
    let mut over = good.clone();
    let last = over.len() - 7;
    over[last] = 9; // endpoint runs past the end
    assert_eq!(parse_boot_keyboard(&over), Err(XhciError::Descriptor));
    assert_eq!(parse_boot_keyboard(&good[..5]), Err(XhciError::Descriptor));
}

#[test]
fn intervals_and_usages_follow_the_tables() {
    assert_eq!(xhci_interval(1, 10), 6); // 10 ms = 80 microframes -> 2^6
    assert_eq!(xhci_interval(1, 1), 3);
    assert_eq!(xhci_interval(3, 7), 6); // 2^(7-1) microframes
    assert_eq!(xhci_interval(3, 0), 0);
    assert_eq!(usage_to_evdev(0x04), Some(30)); // a
    assert_eq!(usage_to_evdev(0x27), Some(11)); // 0
    assert_eq!(usage_to_evdev(0x28), Some(28)); // Enter
    assert_eq!(usage_to_evdev(0x52), Some(103)); // Up
    assert_eq!(usage_to_evdev(0x58), Some(96)); // Keypad Enter
    assert_eq!(usage_to_evdev(0x01), None);
    assert_eq!(usage_to_evdev(0xE0), None, "modifiers come from the bitmap");
    let _ = TRB_NORMAL;
}

#[test]
fn a_device_that_is_not_a_keyboard_is_passed_over_not_failed() {
    let regs = SimRegs::new(Faults {
        mouse: true,
        ..Default::default()
    });
    let n = unsafe {
        device_suite::<HostHal, _, _>(regs.clone(), MAP_LEN, &mut |i, ok, name: &str| {
            assert!(ok, "invariant {i} failed: {name}")
        })
    };
    assert_eq!(n, Ok(0), "a mouse alone is a named skip");
    assert!(
        !regs.0.borrow().running,
        "and the controller is left halted"
    );
}

#[test]
fn keyboard_input_hands_out_bytes_in_order_and_stops_on_a_lie() {
    let (mut x, regs) = up(Faults::default());
    let kb = keyboard(&mut x);
    let mut input = KeyboardInput::new(x, Some(kb));
    assert_eq!(input.getc(), None, "nothing typed, nothing read");
    regs.press([0, 0, 0x52, 0, 0, 0, 0, 0]); // Up: a three-byte sequence
    regs.press([0, 0, 0, 0, 0, 0, 0, 0]);
    regs.press([0, 0, 0x0B, 0, 0, 0, 0, 0]); // h
    let mut got = vec![];
    while let Some(b) = input.getc() {
        got.push(b);
    }
    assert_eq!(
        got, b"\x1b[Ah",
        "the arrow arrives whole, before the letter"
    );
    // A transfer event for another slot: the input halts the controller and goes quiet.
    regs.0.borrow_mut().f.xfer_slot_lie = true;
    regs.press([0, 0, 0x04, 0, 0, 0, 0, 0]);
    assert_eq!(input.getc(), None);
    assert_eq!(input.failed(), Some(XhciError::Unexpected));
    assert!(!regs.0.borrow().running);
    regs.press([0, 0, 0x05, 0, 0, 0, 0, 0]);
    assert_eq!(input.getc(), None, "a halted keyboard types nothing");
}

// --- Hot-plug (ADR-290) --------------------------------------------------------------------------

type Input = KeyboardInput<HostHal, SimRegs>;

/// A controller kept with nothing connected, as an interactive boot keeps it.
fn empty(f: Faults) -> (Input, SimRegs) {
    let (mut x, regs) = up(Faults {
        no_device: true,
        ..f
    });
    assert!(matches!(unsafe { x.bind_keyboard() }, Ok(None)));
    (KeyboardInput::new(x, None), regs)
}

/// Poll for longer than the debounce and a few events, collecting what was typed and reported.
fn settle(input: &mut Input) -> (Vec<u8>, Vec<UsbNotice>) {
    let (mut typed, mut notices) = (vec![], vec![]);
    for _ in 0..400 {
        typed.extend(input.getc());
        notices.extend(input.take_notice());
    }
    (typed, notices)
}

const HELD_A: [u8; 8] = [0x02, 0, 0x04, 0, 0, 0, 0, 0];
const B: [u8; 8] = [0, 0, 0x05, 0, 0, 0, 0, 0];

#[test]
fn a_keyboard_plugged_in_after_start_types() {
    let (mut input, regs) = empty(Faults::default());
    assert_eq!(settle(&mut input), (vec![], vec![]));
    regs.0.borrow_mut().plug(2);
    assert_eq!(
        settle(&mut input).1,
        [UsbNotice::Attached {
            port: 3,
            hub_port: 0
        }]
    );
    regs.press(B);
    assert_eq!(settle(&mut input).0, b"b");
}

#[test]
fn a_keyboard_pulled_out_mid_report_releases_its_keys() {
    let (mut input, regs) = empty(Faults::default());
    regs.0.borrow_mut().plug(0);
    settle(&mut input);
    regs.press(HELD_A);
    regs.0.borrow_mut().unplug(0);
    let mut events = vec![];
    for _ in 0..4 {
        input.service();
        events.extend(std::iter::from_fn(|| input.pop_event()));
    }
    let down: Vec<_> = events
        .iter()
        .filter(|e| e.value == 1)
        .map(|e| e.code)
        .collect();
    let up: Vec<_> = events
        .iter()
        .filter(|e| e.value == 0)
        .map(|e| e.code)
        .collect();
    assert_eq!(down, [42, 30], "the report already in the ring is heard");
    assert_eq!(up, [30, 42], "and nothing stays held");
    assert_eq!(
        input.take_notice(),
        Some(UsbNotice::Detached {
            port: 1,
            hub_port: 0
        })
    );
    assert_eq!(regs.0.borrow().slots, 0);
}

#[test]
fn a_device_pulled_out_mid_enumeration_is_given_up_by_name() {
    let by_transfer = (0..6).map(|k| Faults {
        unplug_after_transfers: Some(k),
        ..Default::default()
    });
    let by_command = [TRB_ENABLE_SLOT, TRB_ADDRESS_DEVICE, TRB_CONFIGURE_EP].map(|c| Faults {
        unplug_on_command: Some(c),
        ..Default::default()
    });
    for f in by_transfer.chain(by_command) {
        let (mut input, regs) = empty(f);
        regs.0.borrow_mut().plug(0);
        let notices = settle(&mut input).1;
        assert!(
            matches!(notices[..], [UsbNotice::GaveUp { port: 1, .. }]),
            "{notices:?}"
        );
        assert_eq!(input.failed(), None, "the controller stays up");
        assert_eq!(regs.0.borrow().slots, 0, "the slot is given back");
        regs.0.borrow_mut().plug(0);
        assert_eq!(
            settle(&mut input).1,
            [UsbNotice::Attached {
                port: 1,
                hub_port: 0
            }]
        );
    }
}

#[test]
fn a_hundred_attach_detach_cycles_leave_the_counts_equal() {
    let (mut input, regs) = empty(Faults::default());
    let frames = || FRAMES.with(|c| c.load(Ordering::Relaxed));
    let before = (frames(), input.dma_regions());
    for i in 0..100 {
        let port = i % 3;
        regs.0.borrow_mut().plug(port);
        let attached = UsbNotice::Attached {
            port: port as u8 + 1,
            hub_port: 0,
        };
        assert_eq!(settle(&mut input).1, [attached], "cycle {i}");
        regs.press(B);
        assert_eq!(settle(&mut input).0, b"b", "cycle {i}");
        assert_eq!(regs.0.borrow().slots, 1);
        regs.0.borrow_mut().unplug(port);
        settle(&mut input);
        assert!(!input.is_bound());
        assert_eq!(regs.0.borrow().slots, 0);
    }
    assert_eq!((frames(), input.dma_regions()), before);
}

#[test]
fn a_chattering_port_is_left_alone_until_it_settles() {
    let (mut input, regs) = empty(Faults::default());
    for _ in 0..500 {
        regs.0.borrow_mut().plug(0);
        assert_eq!(input.getc(), None);
        regs.0.borrow_mut().unplug(0);
        assert_eq!(input.getc(), None);
    }
    assert!(
        regs.0.borrow().commands.is_empty(),
        "nothing was enumerated"
    );
    regs.0.borrow_mut().plug(0);
    assert_eq!(
        settle(&mut input).1,
        [UsbNotice::Attached {
            port: 1,
            hub_port: 0
        }]
    );
}

#[test]
fn a_second_keyboard_is_taken_when_the_first_leaves() {
    let (mut input, regs) = empty(Faults::default());
    regs.0.borrow_mut().plug(0);
    settle(&mut input);
    regs.0.borrow_mut().plug(4);
    assert_eq!(settle(&mut input).1, [], "one keyboard at a time");
    regs.0.borrow_mut().unplug(0);
    assert_eq!(
        settle(&mut input).1,
        [
            UsbNotice::Detached {
                port: 1,
                hub_port: 0
            },
            UsbNotice::Attached {
                port: 5,
                hub_port: 0
            }
        ]
    );
}

// --- One hub tier (ADR-298) ----------------------------------------------------------------------

/// `wPortStatus` speed bits.
const FULL: u16 = 0;
const LOW: u16 = 1 << 9;
const HIGH: u16 = 1 << 10;

fn hub(speed: u32) -> Faults {
    Faults {
        no_device: true,
        hub: Some(speed),
        ..Default::default()
    }
}

/// A kept controller with the hub already set up and nothing behind it.
fn hubbed(f: Faults) -> (Input, SimRegs) {
    let (mut x, regs) = up(f);
    assert!(matches!(unsafe { x.bind_keyboard() }, Ok(None)));
    (KeyboardInput::new(x, None), regs)
}

const BEHIND: UsbNotice = UsbNotice::Attached {
    port: 2,
    hub_port: 3,
};
const BEHIND_GONE: UsbNotice = UsbNotice::Detached {
    port: 2,
    hub_port: 3,
};

#[test]
fn a_keyboard_behind_a_full_speed_hub_is_found_at_boot_and_types() {
    let (mut x, regs) = up(hub(1));
    regs.0.borrow_mut().plug_child(3, FULL);
    let kb = unsafe { x.bind_keyboard() }.expect("bound").expect("found");
    assert_eq!((kb.dev.port, kb.dev.hub_port, kb.dev.slot), (2, 3, 2));
    {
        let s = regs.0.borrow();
        // xHCI 6.2.2: route 3, full speed, one context; root hub port 2; no TT.
        assert_eq!(s.addressed[1], [0x0810_0003, 0x0002_0000, 0]);
        // The hub: Hub bit, contexts up to endpoint 3, four ports, no think time below HS.
        assert_eq!(s.configured[0], [0x1C10_0000, 0x0402_0000, 0]);
    }
    let mut input = KeyboardInput::new(x, Some(kb));
    regs.press(B);
    assert_eq!(settle(&mut input), (b"b".to_vec(), vec![]));
}

#[test]
fn a_slow_keyboard_behind_a_high_speed_hub_is_told_its_translator() {
    let (mut input, regs) = hubbed(hub(3));
    regs.0.borrow_mut().plug_child(3, LOW);
    assert_eq!(settle(&mut input).1, [BEHIND]);
    let s = regs.0.borrow();
    // TT hub slot 1, TT port 3 (dword 2); the hub says think time 2 (bits 17:16).
    assert_eq!(s.addressed[1], [0x0820_0003, 0x0002_0000, 0x0301]);
    assert_eq!(s.configured[0], [0x1C30_0000, 0x0402_0000, 0x0002_0000]);
    drop(s);
    regs.0.borrow_mut().unplug_child(3);
    settle(&mut input);
    regs.0.borrow_mut().plug_child(3, HIGH);
    assert_eq!(settle(&mut input).1, [BEHIND]);
    assert_eq!(regs.0.borrow().addressed[2][2], 0, "high speed needs none");
}

#[test]
fn cycles_behind_a_hub_and_of_the_hub_leak_no_slot_or_frame() {
    let (mut input, regs) = hubbed(hub(1));
    let frames = || FRAMES.with(|c| c.load(Ordering::Relaxed));
    let before = (frames(), input.dma_regions());
    for i in 0..100 {
        regs.0.borrow_mut().plug_child(3, FULL);
        assert_eq!(settle(&mut input).1, [BEHIND], "cycle {i}");
        regs.press(B);
        assert_eq!(settle(&mut input).0, b"b", "cycle {i}");
        assert_eq!(regs.0.borrow().slots, 2);
        regs.0.borrow_mut().unplug_child(3);
        assert_eq!(settle(&mut input).1, [BEHIND_GONE]);
        assert_eq!(regs.0.borrow().slots, 1, "the hub alone");
    }
    for i in 0..100 {
        regs.0.borrow_mut().plug_child(3, FULL);
        assert_eq!(settle(&mut input).1, [BEHIND], "cycle {i}");
        regs.press(HELD_A);
        assert_eq!(settle(&mut input).0, b"A");
        regs.0.borrow_mut().unplug(HUB_ROOT);
        assert_eq!(
            settle(&mut input).1,
            [BEHIND_GONE, UsbNotice::HubDetached { port: 2 }]
        );
        assert_eq!(regs.0.borrow().slots, 0);
        regs.0.borrow_mut().hub_ports = Default::default();
        regs.0.borrow_mut().plug(HUB_ROOT);
        assert_eq!(
            settle(&mut input).1,
            [UsbNotice::HubAttached { port: 2, ports: 4 }]
        );
        assert_eq!(regs.0.borrow().slots, 1);
    }
    assert_eq!((frames(), input.dma_regions()), before);
    assert_eq!(input.failed(), None);
}

#[test]
fn a_keystroke_during_a_hub_request_is_kept() {
    let (mut input, regs) = hubbed(hub(1));
    regs.0.borrow_mut().plug_child(3, FULL);
    settle(&mut input);
    regs.0.borrow_mut().f.press_during_hub_request = Some(B);
    regs.0.borrow_mut().plug_child(1, FULL);
    assert_eq!(settle(&mut input), (b"b".to_vec(), vec![]));
    regs.press(HELD_A);
    assert_eq!(settle(&mut input).0, b"A", "and the next one is posted");
    assert_eq!(input.failed(), None);
    // The second keyboard is taken when the first leaves.
    regs.0.borrow_mut().unplug_child(3);
    let second = UsbNotice::Attached {
        port: 2,
        hub_port: 1,
    };
    assert_eq!(settle(&mut input).1, [BEHIND_GONE, second]);
}

#[test]
fn a_hub_that_lies_is_given_up_and_holds_no_slot() {
    let desc = |d: &[u8]| Faults {
        hub_desc: Some(d.to_vec()),
        ..hub(1)
    };
    let bad = [
        desc(&[9, 0x29, 0, 0, 0, 1, 0, 0, 0xFF]),
        desc(&[9, 0x29, 16, 0, 0, 1, 0, 0, 0xFF]),
        desc(&[9, 0x29, 255, 0, 0, 1, 0, 0, 0xFF]),
        desc(&[200, 0x29, 4, 0, 0, 1, 0, 0, 0xFF]),
        desc(&[9, 0x02, 4, 0, 0, 1, 0, 0, 0xFF]),
        desc(&[3, 0x29, 4]),
        Faults {
            short_hub_status: true,
            ..hub(1)
        },
        hub(4),
    ];
    for (i, f) in bad.into_iter().enumerate() {
        let (mut x, regs) = up(f);
        // Whatever the hub does, the boot search goes on and nothing is left enabled.
        let regions = x.dma_regions();
        assert!(matches!(unsafe { x.bind_keyboard() }, Ok(None)), "case {i}");
        assert_eq!(x.dma_regions(), regions, "case {i}");
        assert_eq!(regs.0.borrow().slots, 0, "case {i}");
        let mut input = KeyboardInput::new(x, None);
        assert!(
            matches!(input.take_notice(), Some(UsbNotice::GaveUp { port: 2, .. })),
            "case {i}: the kept machine names what boot passed over"
        );
        let speed = regs.0.borrow().f.hub.unwrap();
        regs.0.borrow_mut().port_change(HUB_ROOT, 1 | speed << 10);
        let notices = settle(&mut input).1;
        assert!(
            matches!(notices[..], [UsbNotice::GaveUp { port: 2, .. }]),
            "case {i}: {notices:?}"
        );
        assert_eq!(regs.0.borrow().slots, 0, "case {i}");
        assert_eq!(input.failed(), None, "case {i}");
    }
}

#[test]
fn a_port_that_never_resets_costs_the_device_not_the_hub() {
    let (mut input, regs) = hubbed(Faults {
        hub_reset_hangs: true,
        ..hub(1)
    });
    regs.0.borrow_mut().plug_child(3, FULL);
    let notices = settle(&mut input).1;
    assert!(
        matches!(
            notices[..],
            [UsbNotice::GaveUp {
                port: 2,
                hub_port: 3,
                error: XhciError::Timeout,
                ..
            }]
        ),
        "{notices:?}"
    );
    assert_eq!(regs.0.borrow().slots, 1);
}

#[test]
fn a_second_tier_is_refused_by_name() {
    let (mut input, regs) = hubbed(Faults {
        child_is_hub: true,
        ..hub(1)
    });
    regs.0.borrow_mut().plug_child(3, FULL);
    let notices = settle(&mut input).1;
    assert!(
        matches!(
            notices[..],
            [UsbNotice::GaveUp {
                hub_port: 3,
                error: XhciError::HubTier,
                ..
            }]
        ),
        "{notices:?}"
    );
    assert_eq!(regs.0.borrow().slots, 1);
}

#[test]
fn a_hub_that_turns_bad_takes_its_keyboard_with_it_and_is_not_retried() {
    let (mut input, regs) = hubbed(hub(1));
    regs.0.borrow_mut().plug_child(3, FULL);
    settle(&mut input);
    regs.press(HELD_A);
    assert_eq!(settle(&mut input).0, b"A");
    regs.0.borrow_mut().f.short_hub_status = true;
    regs.0.borrow_mut().plug_child(1, FULL);
    assert_eq!(
        settle(&mut input).1,
        [BEHIND_GONE, UsbNotice::HubDetached { port: 2 }]
    );
    assert_eq!(regs.0.borrow().slots, 0);
    assert_eq!(input.failed(), None);
}

#[test]
fn a_hub_that_stalls_goes_silent_or_lies_does_not_fail_the_boot() {
    let desc = |d: &[u8]| Faults {
        hub_desc: Some(d.to_vec()),
        ..hub(1)
    };
    let bad = [
        Faults {
            hub_stalls: true,
            ..hub(1)
        },
        Faults {
            hub_silent: true,
            ..hub(1)
        },
        Faults {
            hub_silent_from_reset: true,
            ..hub(1)
        },
        desc(&[9, 0x29, 255, 0, 0, 1, 0, 0, 0xFF]),
        desc(&[200, 0x29, 4, 0, 0, 1, 0, 0, 0xFF]),
    ];
    for (i, f) in bad.into_iter().enumerate() {
        // Alone: the suite passes over it by name and skips.
        let regs = SimRegs::new(f.clone());
        regs.0.borrow_mut().hub_ports[2] = (1 | 1 << 8, 1);
        let mut named = false;
        let r = unsafe {
            device_suite::<HostHal, _, _>(regs.clone(), MAP_LEN, &mut |_, ok, name| {
                named |= ok && name.contains("passed over, port 2");
            })
        };
        assert_eq!(r, Ok(0), "case {i}");
        assert!(named, "case {i}");
        assert_eq!(regs.0.borrow().slots, 0, "case {i}");
        // With a keyboard on a later root port: found, and only its slot is enabled.
        let (mut x, regs) = up(f);
        regs.0.borrow_mut().hub_ports[2] = (1 | 1 << 8, 1);
        regs.0.borrow_mut().portsc[4] = 1 | 1 << 9 | 3 << 10;
        let regions = x.dma_regions();
        let kb = unsafe { x.bind_keyboard() }.expect("boot").expect("found");
        assert_eq!((kb.dev.port, kb.dev.hub_port), (5, 0), "case {i}");
        assert_eq!(regs.0.borrow().slots, 1, "case {i}");
        assert_eq!(x.dma_regions(), regions, "case {i}");
    }
}

fn two_hubs() -> Faults {
    Faults {
        second_hub: true,
        ..hub(1)
    }
}

#[test]
fn an_empty_hub_does_not_hide_a_keyboard_behind_another() {
    // At boot, past an empty hub.
    let (mut x, regs) = up(two_hubs());
    regs.0.borrow_mut().hub2_ports[0] = (1 | 1 << 8, 1);
    let kb = unsafe { x.bind_keyboard() }.expect("boot").expect("found");
    assert_eq!((kb.dev.port, kb.dev.hub_port), (4, 1));
    assert_eq!(regs.0.borrow().slots, 2, "one hub and the keyboard");

    // Neither has one, and the second cannot be read: the first is set up again.
    let (mut x, regs) = up(Faults {
        second_hub_stalls: true,
        ..two_hubs()
    });
    assert!(matches!(unsafe { x.bind_keyboard() }, Ok(None)));
    assert_eq!(regs.0.borrow().slots, 1);
    let mut input = KeyboardInput::new(x, None);
    settle(&mut input);
    regs.0.borrow_mut().plug_child(3, FULL);
    assert_eq!(settle(&mut input).1, [BEHIND]);
}

#[test]
fn a_second_hub_is_refused_by_name_while_the_first_is_in_use() {
    let (mut input, regs) = hubbed(hub(1));
    // Something that is neither keyboard nor mouse on the first hub.
    regs.0.borrow_mut().f.not_boot = true;
    regs.0.borrow_mut().plug_child(3, FULL);
    settle(&mut input);
    regs.0.borrow_mut().f.second_hub = true;
    regs.0.borrow_mut().plug(HUB2_ROOT);
    let notices = settle(&mut input).1;
    assert!(
        matches!(
            notices[..],
            [UsbNotice::GaveUp {
                port: 4,
                error: XhciError::SecondHub,
                ..
            }]
        ),
        "{notices:?}"
    );
    assert_eq!(regs.0.borrow().slots, 1, "the first hub alone");
    // A keyboard pulled from the first hub and put back is still seen: the spare does not take over.
    {
        let mut sim = regs.0.borrow_mut();
        sim.f.not_boot = false;
        sim.unplug_child(3);
        sim.plug_child(3, FULL);
    }
    assert_eq!(settle(&mut input).1, [BEHIND]);
    regs.0.borrow_mut().unplug_child(3);
    assert_eq!(settle(&mut input).1, [BEHIND_GONE]);
    regs.0.borrow_mut().plug_child(3, FULL);
    assert_eq!(settle(&mut input).1, [BEHIND]);
    regs.0.borrow_mut().unplug_child(3);
    assert_eq!(settle(&mut input).1, [BEHIND_GONE]);
    // Once the first is unplugged, the second is taken.
    regs.0.borrow_mut().unplug(HUB_ROOT);
    assert_eq!(
        settle(&mut input).1,
        [
            UsbNotice::HubDetached { port: 2 },
            UsbNotice::HubAttached { port: 4, ports: 4 }
        ]
    );
    assert_eq!(regs.0.borrow().slots, 1);
}

// --- The boot mouse beside the keyboard (ADR-306) ------------------------------------------------

/// Every pointer event one poll yields, as (type, code, signed value).
fn pointer(input: &mut Input) -> Vec<(u16, u16, i32)> {
    input.service();
    core::iter::from_fn(|| input.pop_pointer())
        .map(|e| (e.ty, e.code, e.value as i32))
        .collect()
}

const MOUSE_AT_5: UsbNotice = UsbNotice::MouseAttached {
    port: 5,
    hub_port: 0,
};

/// A keyboard on root port 1 and a mouse on root port 5, both bound.
fn keyboard_and_mouse() -> (Input, SimRegs) {
    let (mut x, regs) = up(Faults {
        mouse_port: Some(4),
        ..Default::default()
    });
    regs.0.borrow_mut().plug(4);
    let kb = unsafe { x.bind_keyboard() }.expect("bound");
    let mut input = KeyboardInput::new(x, kb);
    assert_eq!(settle(&mut input).1, [MOUSE_AT_5]);
    assert!(input.is_bound() && input.has_mouse());
    (input, regs)
}

#[test]
fn a_mouse_moves_and_clicks_while_the_keyboard_types() {
    let (mut input, regs) = keyboard_and_mouse();
    // Right 5, up 2, with the left button going down, and a wheel byte that is not read.
    regs.mouse(&[1, 5, 0xFE, 7]);
    regs.press(B);
    assert_eq!(
        pointer(&mut input),
        [
            (EV_REL, REL_X, 5),
            (EV_REL, REL_Y, -2),
            (EV_KEY, BTN_LEFT, 1),
            (EV_SYN, 0, 0)
        ]
    );
    assert_eq!(settle(&mut input).0, b"b");
    // Both buttons change at once: one batch each.
    regs.mouse(&[2, 0, 0]);
    assert_eq!(
        pointer(&mut input),
        [
            (EV_KEY, BTN_LEFT, 0),
            (EV_SYN, 0, 0),
            (EV_KEY, BTN_RIGHT, 1),
            (EV_SYN, 0, 0)
        ]
    );
}

#[test]
fn a_mouse_that_leaves_lets_its_button_go_and_cycles_leak_nothing() {
    let (mut input, regs) = keyboard_and_mouse();
    let frames = || FRAMES.with(|c| c.load(Ordering::Relaxed));
    let before = (frames(), input.dma_regions());
    for i in 0..50 {
        regs.mouse(&[1, 0, 0]);
        assert_eq!(pointer(&mut input).len(), 2, "cycle {i}");
        regs.0.borrow_mut().unplug(4);
        assert_eq!(pointer(&mut input), [(EV_KEY, BTN_LEFT, 0), (EV_SYN, 0, 0)]);
        settle(&mut input);
        assert!(!input.has_mouse() && input.is_bound());
        assert_eq!(regs.0.borrow().slots, 1);
        regs.0.borrow_mut().plug(4);
        assert_eq!(settle(&mut input).1, [MOUSE_AT_5]);
    }
    assert_eq!((frames(), input.dma_regions()), before);
}

#[test]
fn a_mouse_report_too_short_costs_the_mouse_not_the_keyboard() {
    let (mut input, regs) = keyboard_and_mouse();
    regs.mouse(&[1, 5]);
    assert_eq!(pointer(&mut input), []);
    assert!(!input.has_mouse() && input.is_bound());
    regs.press(B);
    assert_eq!(settle(&mut input).0, b"b");
    assert!(input.failed().is_none());
}

#[test]
fn a_keyboard_and_a_mouse_behind_the_hub_go_with_it() {
    let (mut input, regs) = hubbed(Faults {
        mouse_child: Some(2),
        ..hub(1)
    });
    regs.0.borrow_mut().plug_child(3, FULL);
    regs.0.borrow_mut().plug_child(2, LOW);
    settle(&mut input);
    assert!(input.is_bound() && input.has_mouse());
    assert_eq!(regs.0.borrow().slots, 3);
    regs.mouse(&[0, 0x80, 0x7F]);
    assert_eq!(
        pointer(&mut input),
        [(EV_REL, REL_X, -128), (EV_REL, REL_Y, 127), (EV_SYN, 0, 0)]
    );
    regs.0.borrow_mut().unplug(HUB_ROOT);
    settle(&mut input);
    assert!(!input.is_bound() && !input.has_mouse());
    assert_eq!(regs.0.borrow().slots, 0);
}

// --- A USB disk (REQ-DRV-035, ADR-307) ----------------------------------------------------------

const STICK: UsbNotice = UsbNotice::StickAttached {
    port: 3,
    hub_port: 0,
};
const STICK_GONE: UsbNotice = UsbNotice::StickDetached {
    port: 3,
    hub_port: 0,
};

/// A keyboard on root port 1, a mouse on root port 5 and a disk on root port 3.
fn with_stick(lie: Option<Lie>) -> (Input, SimRegs, Vec<UsbNotice>) {
    let (mut x, regs) = up(Faults {
        mouse_port: Some(4),
        stick_port: Some(2),
        ..Default::default()
    });
    regs.0.borrow_mut().stick.lie = lie;
    regs.0.borrow_mut().plug(4);
    regs.0.borrow_mut().plug(2);
    let kb = unsafe { x.bind_keyboard() }.expect("bound");
    assert!(kb.is_some(), "the disk does not stop the boot search");
    let mut input = KeyboardInput::new(x, kb);
    let notices = settle(&mut input).1;
    (input, regs, notices)
}

fn now() -> u64 {
    CLOCK.with(|c| c.load(Ordering::Relaxed))
}

/// The keyboard still types, the mouse still moves and the controller is up.
fn others_work(input: &mut Input, regs: &SimRegs) {
    regs.press(B);
    assert_eq!(settle(input).0, b"b");
    regs.press([0; 8]);
    settle(input);
    regs.mouse(&[0, 1, 0]);
    assert_eq!(pointer(input).len(), 2);
    assert_eq!(input.failed(), None);
}

fn read(input: &mut Input, block: u64) -> Result<Vec<u8>, StickError> {
    let mut b = vec![0; BLOCK_SIZE];
    input.stick_read(block, &mut b).map(|_| b)
}

#[test]
fn a_disk_reports_its_size_and_reads_and_writes_as_a_block_device() {
    let (mut input, regs, notices) = with_stick(None);
    assert!(notices.contains(&STICK), "{notices:?}");
    let f = input.stick().expect("held");
    assert_eq!((f.block_bytes, f.blocks), (512, 64));
    assert_eq!(
        (f.vendor(), f.product()),
        ("QEMU?[2J", "HARDDISK"),
        "a control byte is never passed on"
    );
    assert_eq!(
        regs.0.borrow().stick.opcodes,
        [0x12, 0x00, 0x03, 0x00, 0x25],
        "nothing is read or written until asked"
    );
    let disk = regs.0.borrow().stick.bytes.clone();
    let frames = || FRAMES.with(|c| c.load(Ordering::Relaxed));
    let before = (frames(), input.dma_regions());
    {
        let mut dev = StickBlocks::new(&mut input);
        assert_eq!(dev.num_blocks(), 8);
        let mut b = [0u8; BLOCK_SIZE];
        // Enough to lap the bulk rings through their link TRBs.
        for i in 0..400 {
            dev.read_block(i % 8, &mut b).expect("read");
            assert_eq!(b[..], disk[i % 8 * BLOCK_SIZE..][..BLOCK_SIZE]);
        }
        assert_eq!(dev.read_block(8, &mut b), Err(StorageError::OutOfRange));
        assert_eq!(
            dev.read_block(0, &mut b[..512]),
            Err(StorageError::BadBlockSize)
        );
        let w = [0x5A; BLOCK_SIZE];
        dev.write_block(7, &w).expect("written");
        dev.flush().expect("flushed");
        dev.read_block(7, &mut b).expect("read back");
        assert_eq!(b, w);
    }
    assert_eq!((frames(), input.dma_regions()), before);
    assert_eq!(regs.0.borrow().stick.bytes[..512], disk[..512]);
    let mut head = [0; 64];
    let f = input.usb_disk(Some(1), &mut head).expect("usbdisk 1");
    assert_eq!((f.blocks, &head[..]), (64, &disk[BLOCK_SIZE..][..64]));
    others_work(&mut input, &regs);
}

#[test]
fn a_disk_that_lies_stalls_or_hangs_fails_that_read_and_nothing_else() {
    let (mut input, regs, _) = with_stick(None);
    for (lie, want) in [
        (Lie::Signature, StickError::Status),
        (Lie::Tag, StickError::Status),
        (Lie::Residue, StickError::Status),
        (Lie::PhaseStatus, StickError::Status),
        (Lie::ShortCsw, StickError::Status),
        (Lie::ShortData, StickError::Short),
        (Lie::Fails(3), StickError::Failed(3)),
        (Lie::StallData, StickError::Short),
        (Lie::ShortCommand, StickError::Short),
        (
            Lie::StallCommand,
            StickError::Usb(XhciError::Transfer(CC_STALL)),
        ),
        (Lie::Hang, StickError::Usb(XhciError::Timeout)),
        (Lie::Late, StickError::Usb(XhciError::Timeout)),
    ] {
        regs.0.borrow_mut().stick.lie = Some(lie);
        let started = now();
        assert_eq!(read(&mut input, 1), Err(want), "{lie:?}");
        assert!(now() - started < IO_BUDGET_NS + 1_000_000_000, "{lie:?}");
        regs.0.borrow_mut().stick.lie = None;
        others_work(&mut input, &regs);
        let want = regs.0.borrow().stick.bytes[BLOCK_SIZE..2 * BLOCK_SIZE].to_vec();
        assert_eq!(read(&mut input, 1), Ok(want), "after {lie:?}");
    }
    // A stalled status is asked for once more, and the read stands.
    regs.0.borrow_mut().stick.lie = Some(Lie::StallStatusOnce);
    assert!(read(&mut input, 1).is_ok());
    others_work(&mut input, &regs);
}

#[test]
fn a_disk_that_cannot_be_recovered_is_let_go() {
    for (lie, want) in [
        (Lie::Dead, StickError::Usb(XhciError::Timeout)),
        (Lie::UnplugOnRead, StickError::Usb(XhciError::Port)),
    ] {
        let (mut input, regs, _) = with_stick(None);
        regs.0.borrow_mut().stick.lie = Some(lie);
        assert_eq!(read(&mut input, 0), Err(want), "{lie:?}");
        assert_eq!(input.stick(), None);
        assert_eq!(read(&mut input, 0), Err(StickError::Absent));
        regs.0.borrow_mut().stick = Disk::default();
        assert!(settle(&mut input).1.contains(&STICK_GONE), "{lie:?}");
        assert_eq!(regs.0.borrow().slots, 2, "keyboard and mouse only");
        others_work(&mut input, &regs);
        regs.0.borrow_mut().plug(2);
        assert!(settle(&mut input).1.contains(&STICK), "{lie:?}");
        assert!(read(&mut input, 0).is_ok());
    }
}

#[test]
fn a_disk_pulled_out_between_reads_is_let_go_and_cycles_leak_nothing() {
    let (mut input, regs, _) = with_stick(None);
    let frames = || FRAMES.with(|c| c.load(Ordering::Relaxed));
    let before = (frames(), input.dma_regions());
    for i in 0..50 {
        regs.0.borrow_mut().unplug(2);
        assert_eq!(settle(&mut input).1, [STICK_GONE], "cycle {i}");
        assert_eq!(regs.0.borrow().slots, 2);
        regs.0.borrow_mut().stick = Disk::default();
        regs.0.borrow_mut().plug(2);
        assert_eq!(settle(&mut input).1, [STICK], "cycle {i}");
        assert!(read(&mut input, 0).is_ok());
    }
    assert_eq!((frames(), input.dma_regions()), before);
    others_work(&mut input, &regs);
}

#[test]
fn a_disk_that_is_no_usable_disk_is_refused_by_name() {
    for (lie, want) in [
        (Lie::NotDisk, StickError::NotDisk),
        (Lie::BlockBytes(2048), StickError::BlockSize),
        (Lie::BlockBytes(0), StickError::BlockSize),
        (Lie::LastLba(u32::MAX), StickError::Capacity),
        (Lie::LastLba(3), StickError::Capacity),
        (Lie::NeverReady, StickError::NotReady),
        (Lie::ShortInquiry, StickError::Short),
        (Lie::Mute, StickError::Usb(XhciError::Timeout)),
    ] {
        let started = now();
        let (mut input, regs, notices) = with_stick(Some(lie));
        assert!(
            notices.contains(&UsbNotice::StickRefused {
                port: 3,
                hub_port: 0,
                error: want
            }),
            "{lie:?}: {notices:?}"
        );
        assert!(
            now() - started < PROBE_BUDGET_NS + 10_000_000_000,
            "{lie:?}"
        );
        assert_eq!(input.stick(), None);
        assert_eq!(regs.0.borrow().slots, 2);
        others_work(&mut input, &regs);
    }
}

#[test]
fn a_disk_behind_the_hub_is_read_and_goes_with_it() {
    let (mut input, regs) = hubbed(Faults {
        stick_child: Some(2),
        ..hub(3)
    });
    regs.0.borrow_mut().plug_child(2, HIGH);
    let notices = settle(&mut input).1;
    assert!(
        notices.contains(&UsbNotice::StickAttached {
            port: 2,
            hub_port: 2
        }),
        "{notices:?}"
    );
    assert!(read(&mut input, 0).is_ok());
    // Pulled from its hub port, and put back.
    regs.0.borrow_mut().unplug_child(2);
    settle(&mut input);
    assert_eq!(input.stick(), None);
    regs.0.borrow_mut().stick = Disk::default();
    regs.0.borrow_mut().plug_child(2, HIGH);
    settle(&mut input);
    assert!(input.stick().is_some());
    // The hub goes bad: what is behind it goes too.
    regs.0.borrow_mut().f.hub_stalls = true;
    regs.0.borrow_mut().plug_child(3, FULL);
    settle(&mut input);
    assert_eq!(input.stick(), None);
    assert_eq!(regs.0.borrow().slots, 0);
}

#[test]
fn a_mouse_leaving_does_not_address_the_held_disk_again() {
    let (mut input, regs, _) = with_stick(None);
    let addressed = regs.0.borrow().addressed.len();
    regs.0.borrow_mut().unplug(4);
    let notices = settle(&mut input).1;
    assert!(
        !notices.contains(&STICK) && !notices.contains(&STICK_GONE),
        "{notices:?}"
    );
    assert_eq!(
        regs.0.borrow().addressed.len(),
        addressed,
        "its port was not reset under it"
    );
}

#[test]
fn a_mass_storage_descriptor_is_read_or_refused() {
    let good = stick_config();
    let d = parse_mass_storage(&good).expect("a disk");
    assert_eq!((d.ep_in, d.ep_out), ((0x81, 512, 0), (0x02, 512, 0)));
    // SuperSpeed companions give the burst.
    let mut ss = good[..25].to_vec();
    ss.extend([6, 0x30, 3, 0, 0, 0]);
    ss.extend(&good[25..]);
    ss.extend([6, 0x30, 200, 0, 0, 0]);
    let d = parse_mass_storage(&ss).expect("a disk");
    assert_eq!((d.ep_in.2, d.ep_out.2), (3, 15));
    for (at, value, want) in [
        (16, 0x62, XhciError::NotKeyboard), // UAS only
        (25, 0, XhciError::Descriptor),
        (28, 3, XhciError::NotKeyboard), // the OUT endpoint is not bulk
        (20, 0x80, XhciError::Descriptor),
    ] {
        let mut c = good.clone();
        c[at] = value;
        assert_eq!(parse_mass_storage(&c), Err(want), "byte {at}");
    }
    assert_eq!(
        parse_mass_storage(&good[..25]),
        Err(XhciError::NotKeyboard),
        "one endpoint is not enough"
    );
}

/// A healthy disk is nothing to the boot suite: alone it is the empty-controller skip.
#[test]
fn the_boot_suite_passes_over_a_disk() {
    for (no_device, want) in [(true, 0), (false, 7)] {
        let regs = SimRegs::new(Faults {
            no_device,
            stick_port: Some(2),
            ..Default::default()
        });
        regs.0.borrow_mut().plug(2);
        let n = unsafe {
            device_suite::<HostHal, _, _>(regs.clone(), MAP_LEN, &mut |_, ok, _: &str| assert!(ok))
        };
        assert_eq!(n, Ok(want));
        assert_eq!(regs.0.borrow().stick.opcodes, [], "nothing is said to it");
    }
}

// --- No device fails or stalls the boot (REQ-DRV-036, ADR-331) ----------------------------------

/// The boot search's whole allowance, and the little the slots given back afterwards may add.
const SEARCH_BOUND: u64 = BOOT_SEARCH_BUDGET_NS + 200_000_000;
const GOOD_ROOT: usize = 6;

/// A controller with the `bad` devices and, when `keyboard`, a good keyboard on a later port.
fn crowd(bad: Vec<(Where, Bad)>, keyboard: bool, f: Faults) -> SimRegs {
    let regs = SimRegs::new(Faults {
        no_device: true,
        bad,
        ..f
    });
    if keyboard {
        regs.0.borrow_mut().portsc[GOOD_ROOT] = 1 | 1 << 9 | 3 << 10;
    }
    regs
}

/// The boot suite over `regs`: its verdict and what it said, within the bound.
fn suite(regs: &SimRegs) -> (Result<usize, (usize, &'static str)>, Vec<String>) {
    let mut said = vec![];
    let started = now();
    let n = unsafe {
        device_suite::<HostHal, _, _>(regs.clone(), MAP_LEN, &mut |_, _, name: &str| {
            said.push(name.to_string())
        })
    };
    // The suite's own 20 ms of listening and its halt come on top.
    assert!(now() - started < SEARCH_BOUND + 300_000_000, "{said:?}");
    (n, said)
}

/// The keyboard kept after the search types.
fn kept_keyboard_types(regs: SimRegs) {
    let (mut x, _) = {
        let (x, r) = unsafe { Driver::init(regs.clone(), MAP_LEN) }.expect("controller up");
        (x, r)
    };
    let started = now();
    let mut kb = unsafe { x.bind_keyboard() }
        .expect("no device is an error")
        .expect("the good keyboard is found");
    assert!(now() - started < SEARCH_BOUND);
    regs.press(B);
    assert_eq!(x.poll_report(&mut kb), Ok(Some(B)));
}

fn refusals(said: &[String]) -> usize {
    said.iter().filter(|s| s.contains("passed over")).count()
}

#[test]
fn a_device_that_fails_any_step_is_named_and_the_search_goes_on() {
    for step in STEPS {
        for bad in [
            Bad::Stall(step),
            Bad::Silent(step),
            Bad::Leave(step),
            Bad::Reset(step),
        ] {
            // A port reset is the hub's or the root port's: a device can only not finish it.
            if step == Step::PortReset && bad != Bad::Silent(step) {
                continue;
            }
            let at = vec![(Where::Root(0), bad.clone())];
            let (n, said) = suite(&crowd(at.clone(), false, Faults::default()));
            assert_eq!(n, Ok(0), "{bad:?} alone: {said:?}");
            assert_eq!(refusals(&said), 1, "{bad:?}: {said:?}");
            let (n, said) = suite(&crowd(at.clone(), true, Faults::default()));
            assert_eq!(n, Ok(7), "{bad:?} before a keyboard: {said:?}");
            kept_keyboard_types(crowd(at, true, Faults::default()));
        }
    }
}

#[test]
fn descriptors_that_cannot_be_read_or_contradict_themselves_are_refused() {
    let head = |total: u16| {
        let t = total.to_le_bytes();
        vec![9, 2, t[0], t[1], 1, 1, 0, 0xA0, 50]
    };
    // A keyboard interface whose interrupt endpoint is number 0.
    let mut endpoint_zero = head(25);
    endpoint_zero.extend([9, 4, 0, 0, 1, 3, 1, 1, 0, 7, 5, 0x80, 3, 8, 0, 7]);
    // Lengths that run past the total.
    let mut overrun = head(18);
    overrun.extend([200, 4, 0, 0, 1, 3, 1, 1, 0]);
    assert_eq!(
        parse_boot_keyboard(&endpoint_zero),
        Err(XhciError::Descriptor)
    );
    let device = |len: u8, kind: u8| {
        let mut d = vec![len, kind, 0, 2, 0, 0, 0, 64];
        d.resize(18, 0);
        d
    };
    for bad in [
        Bad::Says(Step::Desc8, vec![]),
        Bad::Says(Step::Desc8, vec![18, 1, 0]),
        Bad::Says(Step::Device, device(255, 1)),
        Bad::Says(Step::Device, device(18, 9)),
        Bad::Says(Step::Device, vec![18, 1]),
        Bad::Says(Step::ConfigHead, vec![9]),
        Bad::Says(Step::ConfigHead, head(0)),
        Bad::Says(Step::ConfigHead, head(u16::MAX)),
        Bad::Says(Step::Config, head(9)),
        Bad::Says(Step::Config, endpoint_zero.clone()),
        Bad::Says(Step::Config, overrun),
    ] {
        let at = vec![(Where::Root(0), bad.clone())];
        let (n, said) = suite(&crowd(at.clone(), false, Faults::default()));
        assert_eq!(n, Ok(0), "{bad:?}: {said:?}");
        assert_eq!(refusals(&said), 1, "{bad:?}: {said:?}");
        kept_keyboard_types(crowd(at, true, Faults::default()));
    }
}

#[test]
fn several_bad_devices_before_a_keyboard_do_not_hide_it() {
    let bad = |at: fn(usize) -> Where| {
        [Step::Device, Step::Address, Step::PortReset]
            .into_iter()
            .enumerate()
            .map(|(i, s)| (at(i), Bad::Silent(s)))
            .collect::<Vec<_>>()
    };
    let on_roots = bad(Where::Root);
    let (n, said) = suite(&crowd(on_roots.clone(), true, Faults::default()));
    assert_eq!((n, refusals(&said)), (Ok(7), 3), "{said:?}");
    kept_keyboard_types(crowd(on_roots, true, Faults::default()));

    let behind = bad(|i| Where::Child(i as u32 + 1));
    let mut regs = vec![];
    for _ in 0..2 {
        let r = crowd(behind.clone(), false, hub(3));
        for port in 1..=4 {
            r.0.borrow_mut().plug_child(port, HIGH);
        }
        regs.push(r);
    }
    let (n, said) = suite(&regs[0]);
    assert_eq!((n, refusals(&said)), (Ok(7), 3), "{said:?}");
    kept_keyboard_types(regs.pop().unwrap());
}

#[test]
fn bad_devices_together_hold_the_boot_no_longer_than_one_allowance() {
    // Seven root devices and four behind a hub, each silent: more than the allowance covers.
    let mut bad: Vec<(Where, Bad)> = [0, 2, 3, 4, 5, 6, 7]
        .map(|i| (Where::Root(i), Bad::Silent(Step::Device)))
        .to_vec();
    bad.extend((1..=4).map(|p| (Where::Child(p), Bad::Silent(Step::Address))));
    let make = || {
        let r = crowd(bad.clone(), false, hub(3));
        for port in 1..=4 {
            r.0.borrow_mut().plug_child(port, HIGH);
        }
        r
    };
    let (n, said) = suite(&make());
    assert_eq!(n, Ok(0), "{said:?}");
    let regs = make();
    let (mut x, _) = unsafe { Driver::init(regs.clone(), MAP_LEN) }.expect("controller up");
    let started = now();
    assert!(matches!(unsafe { x.bind_keyboard() }, Ok(None)));
    let took = now() - started;
    assert!(
        (BOOT_SEARCH_BUDGET_NS..SEARCH_BOUND).contains(&took),
        "{took}"
    );
    // Twelve devices: what was left when the time ran out was not even addressed.
    assert!(regs.0.borrow().addressed.len() < 12);
}

#[test]
fn a_controller_that_answers_no_command_still_fails_the_suite() {
    let regs = crowd(
        vec![],
        true,
        Faults {
            cmd_dead: true,
            ..Default::default()
        },
    );
    let (n, said) = suite(&regs);
    assert!(matches!(n, Err((3, _))), "{n:?} {said:?}");
    // One that reports a host system error, though it answers.
    let regs = crowd(
        vec![],
        true,
        Faults {
            dies_at_endpoint: true,
            ..Default::default()
        },
    );
    let (n, said) = suite(&regs);
    assert!(matches!(n, Err((3, _))), "{n:?} {said:?}");
}

#[test]
fn a_keyboard_that_types_while_the_suite_listens_does_not_fail_it() {
    let regs = crowd(vec![], true, Faults::default());
    regs.0.borrow_mut().reports.push_back(B);
    let (n, said) = suite(&regs);
    assert_eq!(n, Ok(7), "{said:?}");
}

#[test]
fn a_disk_pulled_from_its_hub_port_mid_read_is_let_go() {
    let (mut input, regs) = hubbed(Faults {
        stick_child: Some(2),
        ..hub(3)
    });
    regs.0.borrow_mut().plug_child(2, HIGH);
    regs.0.borrow_mut().plug_child(3, HIGH);
    settle(&mut input);
    assert!(input.stick().is_some() && input.is_bound());
    regs.0.borrow_mut().stick.lie = Some(Lie::PulledOnRead);
    let started = now();
    assert_eq!(
        read(&mut input, 0),
        Err(StickError::Usb(XhciError::Timeout))
    );
    assert!(now() - started < IO_BUDGET_NS + 3_000_000_000);
    assert_eq!(input.stick(), None);
    assert!(settle(&mut input).1.contains(&UsbNotice::StickDetached {
        port: 2,
        hub_port: 2
    }));
    assert_eq!(regs.0.borrow().slots, 2, "hub and keyboard");
    regs.press(B);
    assert_eq!(settle(&mut input).0, b"b");
    assert_eq!(input.failed(), None);
}

#[test]
fn a_keyboard_reached_as_the_allowance_runs_out_is_given_up_cleanly() {
    // Six silent devices leave little of the allowance; the delay carries the deadline through
    // the good keyboard's enumeration, command by command.
    let bad: Vec<(Where, Bad)> = [0, 1, 2, 3, 4, 5]
        .map(|i| (Where::Root(i), Bad::Silent(Step::Device)))
        .to_vec();
    let (mut found, mut lost) = (0, 0);
    for delay_ms in (5..400).step_by(5) {
        for silent in 3..=bad.len() {
            let regs = crowd(
                bad[..silent].to_vec(),
                true,
                Faults {
                    command_delay_ns: delay_ms * 1_000_000,
                    ..Default::default()
                },
            );
            LATE.with(|l| l.borrow_mut().clear());
            let (mut x, _) = unsafe { Driver::init(regs.clone(), MAP_LEN) }.expect("controller up");
            let started = now();
            let kb = unsafe { x.bind_keyboard() }.expect("no device is an error");
            assert!(now() - started < SEARCH_BOUND + BOOT_REQUEST_BUDGET_NS + 2_000_000_000);
            assert_eq!(
                regs.0.borrow().slots,
                kb.is_some() as u32,
                "no slot is leaked: {delay_ms} ms, {silent}"
            );
            if kb.is_some() {
                found += 1;
            } else {
                lost += 1;
            }
        }
    }
    assert!(found > 0 && lost > 0, "the sweep crosses the deadline");
}
