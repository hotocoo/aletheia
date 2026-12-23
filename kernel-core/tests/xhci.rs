//! Hosted proof of the xHCI driver (ADR-253) against a simulated controller with one USB keyboard
//! on a root port. The simulation follows the xHCI 1.2 ring, context and event protocol closely
//! enough to run the driver unchanged, and can be told to break it in named ways.

use kernel_core::nvme::NvmeRegs;
use kernel_core::vinput::{BTN_LEFT, BTN_RIGHT, EV_KEY, EV_REL, EV_SYN, REL_X, REL_Y};
use kernel_core::virtioblk::VirtioHal;
use kernel_core::xhci::{
    device_suite, parse_boot_keyboard, usage_to_evdev, xhci_interval, BootKeyboard, Xhci,
    XhciError, CC_SHORT_PACKET, CC_STALL, CC_SUCCESS, MAP_LEN, TRB_ADDRESS_DEVICE,
    TRB_COMMAND_COMPLETION, TRB_CONFIGURE_EP, TRB_DATA, TRB_DISABLE_SLOT, TRB_ENABLE_SLOT,
    TRB_EVALUATE_CTX, TRB_LINK, TRB_NORMAL, TRB_PORT_STATUS_CHANGE, TRB_SETUP, TRB_STATUS,
    TRB_TRANSFER_EVENT,
};
use kernel_core::xhci::{KeyboardInput, UsbNotice};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

const PAGE: usize = 4096;

struct HostHal;

thread_local! {
    static FRAMES: AtomicU64 = const { AtomicU64::new(0) };
    static CLOCK: AtomicU64 = const { AtomicU64::new(0) };
}

impl VirtioHal for HostHal {
    fn now_ns() -> u64 {
        CLOCK.with(|c| c.fetch_add(1_000_000, Ordering::Relaxed))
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
        wr64(t, param);
        wr32(t + 8, status);
        wr32(t + 12, control | self.pcs as u32);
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
                let hangs = self.f.hub_reset_hangs;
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

    fn command(&mut self) {
        while let Some((at, param, _status, control)) = self.cmd.next() {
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
                    let reply: Option<Vec<u8>> = match (rt, rq) {
                        (0x80, 6) => match value >> 8 {
                            1 => {
                                Some(self.device_desc(if hub || (behind && self.f.child_is_hub) {
                                    9
                                } else {
                                    0
                                }))
                            }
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
                        _ if hub => self.hub_request(self.dev[n].root, req),
                        _ => None,
                    };
                    let Some(reply) = reply else {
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
            _ if op == 0x04 => !s.running as u32,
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
                    if s.portsc[i] & 1 != 0 {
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
    // (being enumerated, hub, keyboard, mouse).
    assert_eq!(x.dma_regions(), 26);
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
