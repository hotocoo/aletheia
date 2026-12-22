//! Hosted proof of the NVMe driver (ADR-223) against a simulated controller that follows the NVM
//! Express Base Specification's queue protocol - and can be told to break it in named ways.

use kernel_core::devirq::{IrqSample, RunFault};
use kernel_core::nvme::{
    device_suite, fallback_suite, interrupt_suite, Nvme, NvmeRegs, REG_ACQ, REG_AQA, REG_ASQ,
    REG_CAP, REG_CC, REG_CSTS, REG_DOORBELL_BASE, REG_INTMS, REG_VS,
};
use kernel_core::storage::{BlockDevice, Journal, StorageError, BLOCK_SIZE, DATA_START};
use kernel_core::virtioblk::VirtioHal;
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};

const PAGE: usize = 4096;

struct HostHal;

thread_local! {
    static CLOCK: AtomicU64 = const { AtomicU64::new(0) };
    /// Interrupts the simulated controller raised, times the platform wait halted the CPU, and the
    /// controller the wait lets answer while it sleeps.
    static IRQS: Cell<u64> = const { Cell::new(0) };
    static SLEEPS: Cell<u64> = const { Cell::new(0) };
    /// Times the driver called the platform wait, ready or not.
    static WAITS: Cell<u64> = const { Cell::new(0) };
    static DEVICE: Cell<*const Sim> = const { Cell::new(std::ptr::null()) };
    static CLOCK_ANSWERS_AFTER: Cell<u32> = const { Cell::new(0) };
}

impl VirtioHal for HostHal {
    fn now_ns() -> u64 {
        // A controller that runs beside the CPU answers between two looks at the clock: the
        // countdown names which look it answers after.
        let left = CLOCK_ANSWERS_AFTER.with(Cell::get);
        if left > 0 {
            CLOCK_ANSWERS_AFTER.with(|c| c.set(left - 1));
            if left == 1 {
                // SAFETY: DEVICE points at the Sim the running test owns.
                DEVICE.with(|d| unsafe { (*d.get()).deliver() });
            }
        }
        CLOCK.with(|c| c.fetch_add(1_000_000, Ordering::Relaxed))
    }
    fn alloc_frame() -> Option<usize> {
        let layout = std::alloc::Layout::from_size_align(PAGE, PAGE).unwrap();
        // SAFETY: non-zero layout; leaked on purpose (a device frame lives as long as the test).
        let p = unsafe { std::alloc::alloc_zeroed(layout) };
        (!p.is_null()).then_some(p as usize)
    }
    fn barrier() {}
}

/// Named ways the simulated controller misbehaves.
#[derive(Clone, Copy, Default)]
struct Faults {
    never_ready: bool,
    fatal_on_enable: bool,
    /// Report a CID one higher than the command's, for NVM (I/O queue) commands.
    cid_lie: bool,
    /// Report Status Code 0x02 (Invalid Field) for NVM commands.
    io_status: Option<u16>,
    /// Never post completions for NVM commands.
    drop_io: bool,
    /// Report SQ id 7 for NVM commands.
    sqid_lie: bool,
    /// Controller comes out of firmware already enabled.
    starts_enabled: bool,
    /// The test armed an interrupt vector: the I/O CQ must be created with IEN, and only then.
    armed: bool,
    /// The controller answers only while the CPU sleeps (the platform wait lets it run), the way a
    /// real device completes after the doorbell, not during it.
    deferred: bool,
    /// The controller never raises an interrupt although the CQ enabled one.
    no_irq: bool,
    /// The controller raises two interrupts per completion (status never cleared).
    storm: bool,
    /// The controller never sees the CQ head doorbell (the driver skipped writing it).
    skip_cq_doorbell: bool,
    /// The controller answers each I/O command after its doorbell, on the CPU's SECOND look at the
    /// clock (the driver's first is its start time), the way silicon does: a command the driver stops waiting for completes LATE, into
    /// the slot and the data frame the next command would use (ADR-266).
    late: bool,
    /// Post the completions of one doorbell in reverse order.
    reverse: bool,
    /// Misbehave on the I/O command with this ordinal (the first is 1): an error status, no
    /// completion, a second completion, or a command id nobody issued (ADR-291).
    fail_nth: usize,
    drop_nth: usize,
    dup_nth: usize,
    foreign_nth: usize,
}

#[derive(Clone, Copy)]
struct Geometry {
    lbads: u32,
    metadata: u32,
    nsze: u64,
    vwc: bool,
    mpsmin: u64,
    css_nvm: bool,
    dstrd: u64,
    mqes: u64,
    scratch: bool,
    mdts: u8,
}

impl Geometry {
    fn healthy(lbads: u32, blocks: u64) -> Self {
        Geometry {
            lbads,
            metadata: 0,
            nsze: blocks * (BLOCK_SIZE as u64 >> lbads),
            vwc: true,
            mpsmin: 0,
            css_nvm: true,
            dstrd: 0,
            mqes: 63,
            scratch: true,
            mdts: 7,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct DevQueue {
    sq: usize,
    cq: usize,
    depth: u16,
    sq_head: u16,
    cq_tail: u16,
    phase: bool,
    cqid: u16,
    ien: bool,
    /// The CQ head the driver last told the controller (its head doorbell).
    cq_head: u16,
}

struct State {
    g: Geometry,
    f: Faults,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    intms: u32,
    queues: [Option<DevQueue>; 2],
    disk: Vec<u8>,
    /// Protocol violations the DRIVER committed, recorded by the controller.
    violations: Vec<&'static str>,
    flushes: usize,
    io_commands: usize,
    /// I/O submission doorbells rung, and the data pages each I/O command moved.
    io_doorbells: usize,
    pages: Vec<usize>,
    /// Commands the doorbell accepted that a deferred controller has not answered yet.
    pending: Vec<(usize, usize)>,
    /// The MSI-X vector the I/O CQ was created with.
    io_vector: Option<u16>,
}

struct Sim {
    st: RefCell<State>,
}

unsafe fn rd32(a: usize) -> u32 {
    (a as *const u32).read_volatile()
}
unsafe fn wr32(a: usize, v: u32) {
    (a as *mut u32).write_volatile(v)
}

impl Sim {
    fn new(g: Geometry, f: Faults) -> Self {
        let disk = vec![0u8; (g.nsze as usize) << g.lbads];
        let (cc, csts) = if f.starts_enabled { (1, 1) } else { (0, 0) };
        Sim {
            st: RefCell::new(State {
                g,
                f,
                cc,
                csts,
                aqa: 0,
                asq: 0,
                acq: 0,
                intms: 0,
                queues: [None, None],
                disk,
                violations: vec![],
                flushes: 0,
                io_commands: 0,
                io_doorbells: 0,
                pages: vec![],
                pending: vec![],
                io_vector: None,
            }),
        }
    }

    fn cap(g: &Geometry) -> u64 {
        g.mqes | 1 << 16 | 20 << 24 | g.dstrd << 32 | (g.css_nvm as u64) << 37 | g.mpsmin << 48
    }

    fn post(s: &mut State, qid: usize, cid: u16, sqid: u16, status: u16, dw0: u32) {
        let cqid = s.queues[qid].unwrap().cqid as usize;
        let q = s.queues[qid].unwrap();
        let cq = s.queues[cqid].unwrap();
        // A controller never overwrites an entry the driver has not freed (NVMe 1.4 §4.1.1: the
        // queue is full when tail + 1 == head). Real ones stall the command; here it is recorded.
        if (cq.cq_tail + 1) % cq.depth == cq.cq_head {
            s.violations
                .push("completion owed to a full queue: the CQ head doorbell was not written");
            return;
        }
        let slot = cq.cq + cq.cq_tail as usize * 16;
        // SAFETY: the driver handed this CQ frame to the controller.
        unsafe {
            wr32(slot, dw0);
            wr32(slot + 4, 0);
            wr32(slot + 8, q.sq_head as u32 | (sqid as u32) << 16);
            wr32(
                slot + 12,
                cid as u32 | (cq.phase as u32) << 16 | (status as u32) << 17,
            );
        }
        let c = s.queues[cqid].as_mut().unwrap();
        c.cq_tail = (c.cq_tail + 1) % c.depth;
        if c.cq_tail == 0 {
            c.phase = !c.phase;
        }
        if c.ien && !s.f.no_irq {
            IRQS.with(|i| i.set(i.get() + 1 + s.f.storm as u64));
        }
    }

    /// A deferred controller answers what it was told, while the CPU sleeps.
    fn deliver(&self) {
        let mut s = self.st.borrow_mut();
        for (qid, sqe) in std::mem::take(&mut s.pending) {
            Sim::execute(&mut s, qid, sqe);
        }
    }

    fn execute(s: &mut State, qid: usize, sqe: usize) {
        // SAFETY: the SQE lies in the driver's SQ frame.
        let dw: Vec<u32> = (0..16).map(|i| unsafe { rd32(sqe + 4 * i) }).collect();
        let opcode = (dw[0] & 0xFF) as u8;
        let cid = (dw[0] >> 16) as u16;
        let nsid = dw[1];
        let prp1 = dw[6] as usize | (dw[7] as usize) << 32;
        let (c10, c11, c12) = (dw[10], dw[11], dw[12]);
        let ok = |s: &mut State| Sim::post(s, qid, cid, qid as u16, 0, 0);
        if qid == 0 {
            match opcode {
                0x06 if c10 == 1 => {
                    let mut id = [0u8; 4096];
                    id[24..32].copy_from_slice(b"SIM NVME");
                    let sn: &[u8] = if s.g.scratch {
                        b"ALETHEIA-SCRATCH    "
                    } else {
                        b"S3EWNX0M123456      "
                    };
                    id[4..24].copy_from_slice(sn);
                    id[516..520].copy_from_slice(&1u32.to_le_bytes());
                    id[525] = s.g.vwc as u8;
                    id[77] = s.g.mdts;
                    unsafe { std::ptr::copy_nonoverlapping(id.as_ptr(), prp1 as *mut u8, 4096) };
                    ok(s);
                }
                0x06 if c10 == 0 && nsid == 1 => {
                    let mut id = [0u8; 4096];
                    id[0..8].copy_from_slice(&s.g.nsze.to_le_bytes());
                    id[25] = 0;
                    id[26] = 0;
                    let lbaf = s.g.metadata | s.g.lbads << 16;
                    id[128..132].copy_from_slice(&lbaf.to_le_bytes());
                    unsafe { std::ptr::copy_nonoverlapping(id.as_ptr(), prp1 as *mut u8, 4096) };
                    ok(s);
                }
                0x05 => {
                    let ien = c11 & 2 != 0;
                    if ien != s.f.armed {
                        s.violations
                            .push("io cq interrupt enable does not match the armed vector");
                    }
                    s.io_vector = ien.then_some((c11 >> 16) as u16);
                    s.queues[(c10 & 0xFFFF) as usize] = Some(DevQueue {
                        cq: prp1,
                        depth: (c10 >> 16) as u16 + 1,
                        phase: true,
                        cqid: 1,
                        ien,
                        ..Default::default()
                    });
                    ok(s);
                }
                0x01 => {
                    let q = s.queues[1].as_mut().expect("cq before sq");
                    q.sq = prp1;
                    q.cqid = (c11 >> 16) as u16;
                    ok(s);
                }
                _ => Sim::post(s, qid, cid, 0, 0x01, 0),
            }
            return;
        }
        s.io_commands += 1;
        let nth = s.io_commands;
        if s.f.drop_io || nth == s.f.drop_nth {
            return;
        }
        let rcid = if nth == s.f.foreign_nth {
            cid.wrapping_add(100)
        } else if s.f.cid_lie {
            cid.wrapping_add(1)
        } else {
            cid
        };
        let sqid = if s.f.sqid_lie { 7 } else { qid as u16 };
        if let Some(st) = s.f.io_status.or((nth == s.f.fail_nth).then_some(0x02)) {
            Sim::post(s, qid, rcid, sqid, st, 0);
            return;
        }
        let slba = c10 as u64 | (c11 as u64) << 32;
        let nlb = (c12 & 0xFFFF) as u64 + 1;
        let off = (slba as usize) << s.g.lbads;
        let len = (nlb as usize) << s.g.lbads;
        let limit = (s.g.mdts != 0).then(|| PAGE << s.g.mdts);
        let status = match opcode {
            0x00 => {
                s.flushes += 1;
                0
            }
            _ if slba + nlb > s.g.nsze => 0x80, // LBA out of range
            _ if limit.is_some_and(|l| len > l) => {
                s.violations.push("a transfer larger than MDTS");
                0x02
            }
            0x01 | 0x02 => {
                let prp2 = dw[8] as usize | (dw[9] as usize) << 32;
                let mut at = off;
                for (addr, n) in prp_segments(s, prp1, prp2, len) {
                    // SAFETY: the driver handed these pages to the controller; the disk range
                    // was bounded above.
                    unsafe {
                        if opcode == 0x01 {
                            std::ptr::copy_nonoverlapping(
                                addr as *const u8,
                                s.disk[at..].as_mut_ptr(),
                                n,
                            )
                        } else {
                            std::ptr::copy_nonoverlapping(s.disk[at..].as_ptr(), addr as *mut u8, n)
                        }
                    }
                    at += n;
                }
                s.pages.push(len.div_ceil(PAGE));
                0
            }
            _ => 0x01,
        };
        Sim::post(s, qid, rcid, sqid, status, 0);
        if nth == s.f.dup_nth {
            Sim::post(s, qid, rcid, sqid, status, 0);
        }
    }
}

/// The memory a command's PRPs name (NVM Express Base §4.3), written from the specification: PRP1
/// may start inside a page; if what is left fits one page PRP2 is that page, else PRP2 points at a
/// list of page addresses.
fn prp_segments(s: &mut State, prp1: usize, prp2: usize, len: usize) -> Vec<(usize, usize)> {
    let first = len.min(PAGE - prp1 % PAGE);
    let mut out = vec![(prp1, first)];
    let mut left = len - first;
    if left == 0 {
        return out;
    }
    let pages: Vec<usize> = if left <= PAGE {
        vec![prp2]
    } else {
        let count = left.div_ceil(PAGE);
        if !prp2.is_multiple_of(8) || prp2 % PAGE + count * 8 > PAGE {
            s.violations.push("a PRP list unaligned or off its page");
        }
        // SAFETY: the driver handed the list page to the controller.
        (0..count)
            .map(|i| unsafe { ((prp2 + 8 * i) as *const u64).read_volatile() as usize })
            .collect()
    };
    for p in pages {
        if !p.is_multiple_of(PAGE) {
            s.violations.push("a PRP entry that is not page aligned");
        }
        let n = left.min(PAGE);
        out.push((p, n));
        left -= n;
    }
    out
}

impl NvmeRegs for Sim {
    fn r32(&self, off: usize) -> u32 {
        let s = self.st.borrow();
        let cap = Sim::cap(&s.g);
        match off {
            o if o == REG_CAP => cap as u32,
            o if o == REG_CAP + 4 => (cap >> 32) as u32,
            o if o == REG_VS => 0x0001_0400,
            o if o == REG_CC => s.cc,
            o if o == REG_CSTS => s.csts,
            o if o == REG_INTMS => s.intms,
            _ => 0,
        }
    }

    fn w32(&self, off: usize, v: u32) {
        let mut s = self.st.borrow_mut();
        let stride = 4usize << s.g.dstrd;
        match off {
            o if o == REG_CC => {
                s.cc = v;
                if v & 1 == 0 {
                    // A controller reset deletes every queue and ends what they held (NVMe §3.7.2).
                    s.csts = 0;
                    s.queues = [None, None];
                    s.pending.clear();
                } else if s.f.fatal_on_enable {
                    s.csts = 2;
                } else if !s.f.never_ready {
                    s.queues[0] = Some(DevQueue {
                        sq: s.asq as usize,
                        cq: s.acq as usize,
                        depth: (s.aqa & 0xFFF) as u16 + 1,
                        phase: true,
                        cqid: 0,
                        ..Default::default()
                    });
                    s.csts = 1;
                }
            }
            o if o == REG_INTMS => s.intms |= v,
            o if [REG_AQA, REG_ASQ, REG_ASQ + 4, REG_ACQ, REG_ACQ + 4].contains(&o) => {
                if s.cc & 1 != 0 {
                    s.violations
                        .push("admin queue registers written while enabled");
                }
                match o {
                    o if o == REG_AQA => s.aqa = v,
                    o if o == REG_ASQ => s.asq = (s.asq & !0xFFFF_FFFF) | v as u64,
                    o if o == REG_ASQ + 4 => s.asq = (s.asq & 0xFFFF_FFFF) | (v as u64) << 32,
                    o if o == REG_ACQ => s.acq = (s.acq & !0xFFFF_FFFF) | v as u64,
                    _ => s.acq = (s.acq & 0xFFFF_FFFF) | (v as u64) << 32,
                }
            }
            o if o >= REG_DOORBELL_BASE => {
                let idx = (o - REG_DOORBELL_BASE) / stride;
                if !(o - REG_DOORBELL_BASE).is_multiple_of(stride) {
                    s.violations.push("doorbell written off its stride");
                    return;
                }
                let qid = idx / 2;
                if idx % 2 == 1 {
                    // CQ head doorbell: the slots up to `v` are free again.
                    if !s.f.skip_cq_doorbell {
                        if let Some(c) = s.queues[qid].as_mut() {
                            c.cq_head = v as u16;
                        }
                    }
                    return;
                }
                let Some(q) = s.queues[qid] else {
                    s.violations
                        .push("doorbell for a queue that does not exist");
                    return;
                };
                if qid != 0 {
                    s.io_doorbells += 1;
                }
                let mut head = q.sq_head;
                let mut batch = vec![];
                while head != v as u16 {
                    batch.push(q.sq + head as usize * 64);
                    head = (head + 1) % q.depth;
                }
                s.queues[qid].as_mut().unwrap().sq_head = head;
                if s.f.reverse {
                    batch.reverse();
                }
                for sqe in batch {
                    if (s.f.deferred || s.f.late) && qid != 0 {
                        if s.f.late {
                            CLOCK_ANSWERS_AFTER.with(|c| c.set(2));
                        }
                        s.pending.push((qid, sqe));
                    } else {
                        Sim::execute(&mut s, qid, sqe);
                    }
                }
            }
            _ => {}
        }
    }
}

fn open(g: Geometry, f: Faults) -> Result<Nvme<HostHal, Sim>, &'static str> {
    unsafe { Nvme::<HostHal, Sim>::init(Sim::new(g, f)) }.map(|(d, _)| d)
}

/// A controller that answers I/O on the clock after its doorbell, as silicon does: what the suite's
/// wedge invariant needs to leave one command with the controller (ADR-266).
fn late_sim(g: Geometry) -> Sim {
    Sim::new(
        g,
        Faults {
            late: true,
            ..Default::default()
        },
    )
}

fn open_late(sim: &Sim) -> Nvme<HostHal, &Sim> {
    DEVICE.with(|d| d.set(sim));
    unsafe { Nvme::<HostHal, &Sim>::init(sim) }.expect("init").0
}

const GATE_BLOCKS: u64 = 256;

#[test]
fn a_controller_not_marked_scratch_is_never_written() {
    // Someone's SSD (ADR-228): the read-only group runs, the write group does not, and no write
    // or flush command ever reaches the controller.
    let g = Geometry {
        scratch: false,
        ..Geometry::healthy(9, 64)
    };
    let sim = late_sim(g);
    {
        let mut dev = open_late(&sim);
        assert!(!dev.is_scratch());
        assert_eq!(
            dev.write_block(10, &[1u8; BLOCK_SIZE]),
            Err(StorageError::Device)
        );
        assert_eq!(dev.flush(), Err(StorageError::Device));
        let n = device_suite(&mut dev, 999, &mut |i, ok, name: &str| {
            assert!(ok, "{i}: {name}")
        })
        .expect("read-only suite");
        assert_eq!(n, 6, "read-only group count changed - update the gates");
    }
    let s = sim.st.borrow();
    assert!(s.disk.iter().all(|&b| b == 0), "the disk must be untouched");
    assert_eq!(s.flushes, 0);
    assert_eq!(
        s.cc & 1,
        0,
        "a dropped driver leaves the controller disabled"
    );
}

#[test]
fn the_suite_holds_over_a_512_byte_lba_namespace() {
    let sim = late_sim(Geometry::healthy(9, GATE_BLOCKS));
    let mut dev = open_late(&sim);
    assert_eq!(dev.lba_bytes(), 512);
    let mut names = vec![];
    let n = device_suite(&mut dev, GATE_BLOCKS as usize, &mut |i, ok, name: &str| {
        assert!(ok, "invariant {i} failed: {name}");
        names.push(name.to_string());
    })
    .expect("suite");
    assert_eq!(n, 25, "invariant count changed - update the VM gates");
    assert!(names[0].starts_with("nvme: controller enabled"));
    assert!(names[10].starts_with("fs: "));
    drop(dev);
    assert!(
        sim.st.borrow().violations.is_empty(),
        "{:?}",
        sim.st.borrow().violations
    );
}

#[test]
fn the_suite_holds_over_a_4_kib_lba_namespace_and_a_wider_doorbell_stride() {
    let mut g = Geometry::healthy(12, GATE_BLOCKS);
    g.dstrd = 1;
    g.mqes = 3; // depth 4: the wrap invariant crosses the phase flip many times
    let sim = late_sim(g);
    let mut dev = open_late(&sim);
    assert_eq!(dev.lba_bytes(), 4096);
    device_suite(&mut dev, GATE_BLOCKS as usize, &mut |i, ok, name: &str| {
        assert!(ok, "invariant {i} failed: {name}")
    })
    .expect("suite");
}

#[test]
fn the_driver_never_breaks_the_protocol_the_controller_checks() {
    let sim = Sim::new(
        Geometry::healthy(9, 64),
        Faults {
            starts_enabled: true,
            ..Default::default()
        },
    );
    let (mut dev, rep) = unsafe { Nvme::<HostHal, Sim>::init(sim) }.expect("init");
    assert_eq!(&rep.model[..8], b"SIM NVME");
    assert_eq!(rep.namespaces, 1);
    let blk = [7u8; BLOCK_SIZE];
    dev.write_block(20, &blk).unwrap();
    dev.flush().unwrap();
    // Reach the simulator back through a read: violations are recorded state.
    let mut back = [0u8; BLOCK_SIZE];
    dev.read_block(20, &mut back).unwrap();
    assert_eq!(back, blk);
    drop(dev);
}

fn state_after(f: impl FnOnce(&mut Nvme<HostHal, &Sim>), sim: &Sim) {
    let (mut dev, _) = unsafe { Nvme::<HostHal, &Sim>::init(sim) }.expect("init");
    f(&mut dev);
}

impl NvmeRegs for &Sim {
    fn r32(&self, off: usize) -> u32 {
        (**self).r32(off)
    }
    fn w32(&self, off: usize, v: u32) {
        (**self).w32(off, v)
    }
}

#[test]
fn an_enabled_controller_is_disabled_before_its_admin_queue_is_programmed() {
    let sim = Sim::new(
        Geometry::healthy(9, 64),
        Faults {
            starts_enabled: true,
            ..Default::default()
        },
    );
    state_after(|d| d.flush().unwrap(), &sim);
    let s = sim.st.borrow();
    assert!(s.violations.is_empty(), "violations: {:?}", s.violations);
    assert_eq!(
        s.intms & 1,
        1,
        "vector 0 must be masked for a polled driver"
    );
    assert_eq!(s.flushes, 1, "a volatile write cache gets a real FLUSH");
}

#[test]
fn no_volatile_cache_means_no_flush_command() {
    let mut g = Geometry::healthy(9, 64);
    g.vwc = false;
    let sim = Sim::new(g, Faults::default());
    state_after(|d| d.flush().unwrap(), &sim);
    assert_eq!(sim.st.borrow().flushes, 0);
}

#[test]
fn controllers_that_cannot_be_driven_safely_are_refused_at_init() {
    let base = Geometry::healthy(9, 64);
    let cases: Vec<(Geometry, Faults, &str)> = vec![
        (
            base,
            Faults {
                never_ready: true,
                ..Default::default()
            },
            "ready",
        ),
        (
            base,
            Faults {
                fatal_on_enable: true,
                ..Default::default()
            },
            "fatal",
        ),
        (
            Geometry {
                metadata: 8,
                ..base
            },
            Faults::default(),
            "metadata",
        ),
        (
            Geometry {
                lbads: 8,
                nsze: 64,
                ..base
            },
            Faults::default(),
            "LBA size",
        ),
        (
            Geometry { mpsmin: 1, ..base },
            Faults::default(),
            "page size",
        ),
        (
            Geometry {
                css_nvm: false,
                ..base
            },
            Faults::default(),
            "NVM command set",
        ),
        (Geometry { mqes: 0, ..base }, Faults::default(), "MQES"),
        (Geometry { nsze: 0, ..base }, Faults::default(), "empty"),
    ];
    for (g, f, want) in cases {
        match open(g, f) {
            Ok(_) => panic!("expected refusal containing {want:?}"),
            Err(e) => assert!(e.contains(want), "{e:?} should mention {want:?}"),
        }
    }
}

#[test]
fn lying_or_failing_completions_are_errors_never_data() {
    let g = Geometry::healthy(9, 64);
    for f in [
        Faults {
            cid_lie: true,
            ..Default::default()
        },
        Faults {
            sqid_lie: true,
            ..Default::default()
        },
        Faults {
            io_status: Some(0x02),
            ..Default::default()
        },
        Faults {
            drop_io: true,
            ..Default::default()
        },
    ] {
        let mut dev = open(g, f).expect("init succeeds: admin path is honest");
        dev.set_completion_budget_ns(50_000_000);
        let mut buf = [0u8; BLOCK_SIZE];
        assert_eq!(dev.read_block(3, &mut buf), Err(StorageError::Device));
        assert_eq!(dev.write_block(3, &buf), Err(StorageError::Device));
    }
}

#[test]
fn out_of_range_and_wrong_sized_requests_never_reach_the_controller() {
    let sim = Sim::new(Geometry::healthy(9, 64), Faults::default());
    state_after(
        |d| {
            let mut big = [0u8; BLOCK_SIZE];
            assert_eq!(d.read_block(64, &mut big), Err(StorageError::OutOfRange));
            let mut small = [0u8; 512];
            assert_eq!(d.read_block(0, &mut small), Err(StorageError::BadBlockSize));
        },
        &sim,
    );
    assert_eq!(sim.st.borrow().io_commands, 0);
}

// --- Interrupt-driven completions (ADR-264) ----------------------------------------------------

/// The platform wait the tests install: nothing ready means the CPU halts, and the controller
/// answers while it does.
fn platform_wait(ready: &dyn Fn() -> bool) {
    WAITS.with(|c| c.set(c.get() + 1));
    if !ready() {
        SLEEPS.with(|c| c.set(c.get() + 1));
        // SAFETY: DEVICE points at the Sim the running test owns.
        DEVICE.with(|d| unsafe { (*d.get()).deliver() });
    }
}

fn sample() -> IrqSample {
    IrqSample {
        interrupts: IRQS.with(Cell::get),
        sleeps: SLEEPS.with(Cell::get),
        bound_wakes: 0,
    }
}

fn armed_sim(f: Faults) -> Sim {
    IRQS.with(|c| c.set(0));
    SLEEPS.with(|c| c.set(0));
    WAITS.with(|c| c.set(0));
    Sim::new(
        Geometry::healthy(9, GATE_BLOCKS),
        Faults { armed: true, ..f },
    )
}

fn open_armed(sim: &Sim) -> Nvme<HostHal, &Sim> {
    DEVICE.with(|d| d.set(sim));
    let (mut dev, _) = unsafe { Nvme::<HostHal, &Sim>::init_with_io_vector(sim, Some(1)) }
        .expect("init with a vector");
    dev.set_completion_wait(Some(platform_wait))
        .expect("an armed queue takes a wait");
    dev
}

#[test]
fn the_io_queue_is_created_with_the_armed_vector_and_only_then() {
    let sim = armed_sim(Faults::default());
    let _dev = open_armed(&sim);
    assert_eq!(sim.st.borrow().io_vector, Some(1));
    assert!(sim.st.borrow().violations.is_empty());
    // Unarmed: the queue is polled, as before, and the controller checks that too.
    let polled = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let (dev, _) = unsafe { Nvme::<HostHal, &Sim>::init(&polled) }.expect("polled init");
    assert_eq!(dev.io_vector(), None);
    assert_eq!(polled.st.borrow().io_vector, None);
    assert!(polled.st.borrow().violations.is_empty());
}

#[test]
fn a_wait_is_refused_on_a_queue_with_no_interrupt() {
    let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let (mut dev, _) = unsafe { Nvme::<HostHal, &Sim>::init(&sim) }.expect("init");
    assert!(dev.set_completion_wait(Some(platform_wait)).is_err());
    assert!(dev.set_completion_wait(None).is_ok());
}

#[test]
fn the_interrupt_group_holds_when_the_controller_interrupts_and_the_cpu_sleeps() {
    let sim = armed_sim(Faults {
        deferred: true,
        ..Default::default()
    });
    let dev = open_armed(&sim);
    let mut names = vec![];
    let n = interrupt_suite(&dev, 100, &sample, &mut |i, ok, name: &str| {
        assert!(ok, "invariant {i} failed: {name}");
        names.push((i, name.to_string()));
    })
    .expect("interrupt group");
    assert_eq!(n, 8, "interrupt group count changed - update the VM gates");
    assert_eq!(
        names[0].0, 101,
        "the group continues the caller's numbering"
    );
    assert!(names[0]
        .1
        .starts_with("nvme: the I/O queue was created with an interrupt vector"));
    assert!(sim.st.borrow().violations.is_empty());
    let (slept, polled) = dev.completion_counts();
    assert!(slept > 0 && polled == 0);
}

#[test]
fn a_driver_that_polls_fails_the_group_by_name() {
    let sim = armed_sim(Faults::default());
    DEVICE.with(|d| d.set(&sim));
    let (dev, _) = unsafe { Nvme::<HostHal, &Sim>::init_with_io_vector(&sim, Some(1)) }.unwrap();
    // No platform wait installed: every completion is a spin.
    let r = interrupt_suite(&dev, 0, &sample, &mut |_, _, _| {});
    let (idx, name) = r.expect_err("a polling driver must fail");
    assert_eq!(idx, 1);
    assert!(name.contains("wait through the platform"));
}

#[test]
fn a_vector_that_never_fires_is_refused_by_the_run_verdict() {
    let sim = armed_sim(Faults {
        deferred: true,
        no_irq: true,
        ..Default::default()
    });
    let dev = open_armed(&sim);
    let (_, name) = interrupt_suite(&dev, 0, &sample, &mut |_, _, _| {})
        .expect_err("an unarmed source must fail");
    assert_eq!(name, RunFault::NoInterrupt.name());
}

#[test]
fn an_unacknowledged_status_shows_as_extra_interrupts() {
    let sim = armed_sim(Faults {
        deferred: true,
        storm: true,
        ..Default::default()
    });
    let dev = open_armed(&sim);
    let (_, name) =
        interrupt_suite(&dev, 0, &sample, &mut |_, _, _| {}).expect_err("a storm must fail");
    assert_eq!(name, RunFault::ExtraInterrupts.name());
}

/// The lost-wakeup window, deterministic: the controller answers (and its interrupt latches)
/// between the driver's first look and the wait's check, the check is made to report the stale
/// "not ready", and the driver must still finish the command through that one wait.
#[test]
fn a_completion_that_races_the_wait_is_consumed_through_one_wait() {
    let sim = armed_sim(Faults {
        deferred: true,
        ..Default::default()
    });
    let dev = open_armed(&sim);
    let mut back = [0u8; BLOCK_SIZE];
    dev.read_block(0, &mut back).expect("plain read");
    let (i0, s0) = (IRQS.with(Cell::get), SLEEPS.with(Cell::get));
    assert_eq!(
        s0, 1,
        "a plain read sleeps once: the device answers while the CPU waits"
    );
    // Look 1 stamps the start, look 2 is the driver's budget check after its first (empty) look:
    // the controller answers right there, before the wait's own check.
    CLOCK_ANSWERS_AFTER.with(|c| c.set(2));
    let raced = dev.race_read_block(0, &mut back);
    CLOCK_ANSWERS_AFTER.with(|c| c.set(0));
    raced.expect("raced read");
    assert_eq!(
        SLEEPS.with(Cell::get),
        s0 + 1,
        "the stale look sent the CPU to sleep once more"
    );
    assert_eq!(
        IRQS.with(Cell::get),
        i0 + 1,
        "the raced command's interrupt is counted"
    );
}

#[test]
fn a_silent_controller_still_times_out_through_the_platform_wait() {
    let sim = armed_sim(Faults {
        deferred: true,
        drop_io: true,
        ..Default::default()
    });
    let mut dev = open_armed(&sim);
    dev.set_completion_budget_ns(5_000_000);
    let mut back = [0u8; BLOCK_SIZE];
    assert_eq!(dev.read_block(0, &mut back), Err(StorageError::Device));
    assert!(
        SLEEPS.with(Cell::get) > 0,
        "the wait was asked before the bound fired"
    );
}

#[test]
fn the_fallback_group_passes_only_for_a_named_polled_reason() {
    let polled = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let (dev, _) = unsafe { Nvme::<HostHal, &Sim>::init(&polled) }.expect("polled init");
    let mut seen = vec![];
    let n = fallback_suite(&dev, 23, "no MSI-X capability", &mut |i, ok, name: &str| {
        seen.push((i, ok, name.to_string()))
    })
    .expect("a named fallback");
    assert_eq!(n, 1);
    assert_eq!((seen[0].0, seen[0].1), (24, true));
    // An empty reason is a silent fallback.
    assert!(fallback_suite(&dev, 0, "", &mut |_, _, _| {}).is_err());
    // A queue created with an interrupt vector and a wait armed is not a fallback: claiming one is a lie.
    let sim = armed_sim(Faults::default());
    let armed = open_armed(&sim);
    assert!(fallback_suite(&armed, 0, "no MSI-X capability", &mut |_, _, _| {}).is_err());
}

/// The evidence for "completed through the wait" is the wait being CALLED, not the wait being
/// configured: a controller that has already answered when the driver first looks (not deferred)
/// still sees every command enter the platform's wait once. A driver that has a wait set but
/// spins anyway would leave the wait's own counter at zero and fail the group's verdict.
#[test]
fn a_command_is_credited_to_the_wait_only_when_the_wait_was_called() {
    let sim = armed_sim(Faults::default());
    let dev = open_armed(&sim);
    let mut back = [0u8; BLOCK_SIZE];
    for _ in 0..5 {
        dev.read_block(0, &mut back).expect("read");
    }
    assert_eq!(dev.completion_counts(), (5, 0));
    assert_eq!(WAITS.with(Cell::get), 5, "each command entered the wait");
    assert_eq!(
        SLEEPS.with(Cell::get),
        0,
        "an answered command never sleeps"
    );
    // And the group refuses that run by name: no sleep ever took place.
    let (_, name) = interrupt_suite(&dev, 0, &sample, &mut |_, _, _| {})
        .expect_err("a wait that never slept must fail");
    assert_eq!(name, RunFault::NeverSlept.name());
}

/// A driver that never writes the CQ head doorbell stalls the ring at its depth: the controller
/// owes a completion to a full queue. The run (three queue lengths plus one) cannot pass.
#[test]
fn a_skipped_cq_head_doorbell_fails_the_group() {
    let sim = armed_sim(Faults {
        deferred: true,
        skip_cq_doorbell: true,
        ..Default::default()
    });
    let mut dev = open_armed(&sim);
    dev.set_completion_budget_ns(5_000_000);
    assert!(interrupt_suite(&dev, 0, &sample, &mut |_, _, _| {}).is_err());
    assert!(sim
        .st
        .borrow()
        .violations
        .iter()
        .any(|v| v.contains("CQ head doorbell was not written")));
}

// --- A command left with the controller (ADR-266) ----------------------------------------------

/// The hazard itself: a read the driver stopped waiting for completes late, into the completion
/// slot and the data frame the next command would use. Wedged, the driver refuses the next command
/// before its doorbell rings (the controller executes nothing more), and only a reset, which
/// deletes the controller's queues, brings it back, reading the right block with no protocol
/// violation recorded.
#[test]
fn a_command_left_with_the_controller_is_never_answered_into_the_next() {
    let sim = late_sim(Geometry::healthy(9, 64));
    let mut dev = open_late(&sim);
    let (a, b) = ([0x11u8; BLOCK_SIZE], [0x22u8; BLOCK_SIZE]);
    dev.write_block(21, &a).unwrap();
    dev.write_block(22, &b).unwrap();

    dev.set_completion_budget_ns(0);
    let mut back = [0u8; BLOCK_SIZE];
    assert_eq!(dev.read_block(21, &mut back), Err(StorageError::Device));
    assert!(dev.is_wedged(), "a timed-out command wedges the driver");
    dev.set_completion_budget_ns(20_000_000_000);

    let executed = sim.st.borrow().io_commands;
    assert_eq!(dev.read_block(22, &mut back), Err(StorageError::Device));
    assert_eq!(dev.flush(), Err(StorageError::Device));
    assert_eq!(
        sim.st.borrow().io_commands,
        executed,
        "a wedged driver rings no doorbell"
    );

    dev.reset().expect("reset");
    assert!(!dev.is_wedged());
    dev.read_block(22, &mut back).unwrap();
    assert_eq!(back, b, "after the reset the read returns its own block");
    dev.read_block(21, &mut back).unwrap();
    assert_eq!(back, a);
    drop(dev);
    assert!(
        sim.st.borrow().violations.is_empty(),
        "{:?}",
        sim.st.borrow().violations
    );
}

/// A completion that names another command means this one is still outstanding: wedged too.
#[test]
fn a_completion_for_another_command_wedges_the_driver() {
    let sim = Sim::new(
        Geometry::healthy(9, 64),
        Faults {
            cid_lie: true,
            ..Default::default()
        },
    );
    let (dev, _) = unsafe { Nvme::<HostHal, &Sim>::init(&sim) }.expect("init");
    let mut back = [0u8; BLOCK_SIZE];
    assert_eq!(dev.read_block(0, &mut back), Err(StorageError::Device));
    assert!(dev.is_wedged());
    let executed = sim.st.borrow().io_commands;
    assert_eq!(dev.read_block(0, &mut back), Err(StorageError::Device));
    assert_eq!(sim.st.borrow().io_commands, executed);
}

// --- Several commands in flight (ADR-291) --------------------------------------------------------

/// A device over `sim` whose block `i` holds bytes derived from `i`, written one command each.
fn patterned(sim: &Sim) -> Nvme<HostHal, &Sim> {
    let mut dev = unsafe { Nvme::<HostHal, &Sim>::init(sim) }.expect("init").0;
    for i in 0..GATE_BLOCKS as usize {
        dev.write_block(i, &pattern(i)).expect("write");
    }
    let mut s = sim.st.borrow_mut();
    s.io_commands = 0;
    s.io_doorbells = 0;
    s.pages.clear();
    drop(s);
    dev
}

fn pattern(i: usize) -> [u8; BLOCK_SIZE] {
    std::array::from_fn(|j| (i * 31 + j + j / 256) as u8)
}

fn read_matches(dev: &Nvme<HostHal, &Sim>, start: usize, blocks: usize) -> bool {
    let mut out = vec![0u8; blocks * BLOCK_SIZE];
    dev.read_run(start, &mut out).is_ok()
        && out
            .chunks(BLOCK_SIZE)
            .enumerate()
            .all(|(i, b)| b == pattern(start + i))
}

#[test]
fn a_run_goes_out_several_commands_to_a_doorbell_and_wraps_both_queues() {
    let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let dev = patterned(&sim);
    assert!(read_matches(&dev, 3, 48));
    {
        let s = sim.st.borrow();
        assert_eq!((s.io_commands, s.io_doorbells), (6, 2));
        assert_eq!(s.pages, vec![8; 6]);
    }
    // Odd lengths walk the batches across the end of both 16-entry queues many times.
    for len in [1, 2, 3, 9, 17, 33, 47, 53, 2, 41] {
        assert!(read_matches(&dev, len, len), "run of {len}");
    }
    assert!(sim.st.borrow().violations.is_empty());
}

#[test]
fn completions_in_reverse_order_are_matched_to_their_commands() {
    let f = Faults {
        reverse: true,
        ..Default::default()
    };
    let sim = Sim::new(Geometry::healthy(12, GATE_BLOCKS), f);
    let dev = patterned(&sim);
    for _ in 0..5 {
        assert!(read_matches(&dev, 7, 48));
    }
    assert!(!dev.is_wedged());
}

#[test]
fn mdts_and_the_queue_size_bound_each_command_and_each_batch() {
    // (MDTS, MQES, pages per command, commands, doorbells) for a run of 8 blocks.
    for (mdts, mqes, per, commands, doorbells) in [
        (1u8, 63u64, 2, 4, 1),
        (2, 63, 4, 2, 1),
        (0, 63, 8, 1, 1),
        (1, 1, 2, 4, 4),
        (1, 2, 2, 4, 2),
    ] {
        let g = Geometry {
            mdts,
            mqes,
            ..Geometry::healthy(9, GATE_BLOCKS)
        };
        let sim = Sim::new(g, Faults::default());
        let dev = patterned(&sim);
        assert!(read_matches(&dev, 1, 8));
        let s = sim.st.borrow();
        assert_eq!(s.pages, vec![per; commands], "mdts {mdts} mqes {mqes}");
        assert_eq!(s.io_doorbells, doorbells, "mdts {mdts} mqes {mqes}");
        assert!(s.violations.is_empty(), "{:?}", s.violations);
    }
}

#[test]
fn one_failed_command_fails_the_run_after_the_others_are_reaped() {
    let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let dev = patterned(&sim);
    sim.st.borrow_mut().f.fail_nth = 2;
    let mut out = vec![0xEE; 32 * BLOCK_SIZE];
    assert_eq!(dev.read_run(0, &mut out), Err(StorageError::Device));
    assert!(
        out.iter().all(|&b| b == 0xEE),
        "nothing of the batch is data"
    );
    // Every command was answered, so the queue is in step and nothing is left with the device.
    assert!(!dev.is_wedged());
    assert!(read_matches(&dev, 0, 32));
}

#[test]
fn a_lost_foreign_or_repeated_completion_wedges_the_driver_and_hands_back_nothing() {
    for name in ["lost", "foreign", "repeated"] {
        let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
        let mut dev = patterned(&sim);
        {
            let mut s = sim.st.borrow_mut();
            match name {
                "lost" => s.f.drop_nth = 2,
                "foreign" => s.f.foreign_nth = 2,
                _ => s.f.dup_nth = 2,
            }
        }
        let mut out = vec![0xEE; 32 * BLOCK_SIZE];
        assert_eq!(
            dev.read_run(0, &mut out),
            Err(StorageError::Device),
            "{name}"
        );
        assert!(out.iter().all(|&b| b == 0xEE), "{name}: handed back data");
        assert!(dev.is_wedged(), "{name}");
        let doorbells = sim.st.borrow().io_doorbells;
        assert_eq!(dev.read_run(0, &mut out), Err(StorageError::Device));
        assert_eq!(sim.st.borrow().io_doorbells, doorbells, "{name}");
        dev.reset().expect("reset");
        assert!(read_matches(&dev, 0, 32), "{name}");
    }
}

#[test]
fn a_run_completes_through_the_wait_with_several_in_flight() {
    let f = Faults {
        armed: true,
        deferred: true,
        reverse: true,
        ..Default::default()
    };
    let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), f);
    DEVICE.with(|d| d.set(&sim));
    let mut dev = unsafe { Nvme::<HostHal, &Sim>::init_with_io_vector(&sim, Some(1)) }
        .expect("init")
        .0;
    dev.set_completion_wait(Some(platform_wait)).expect("armed");
    let mut out = vec![0u8; 48 * BLOCK_SIZE];
    assert_eq!(dev.read_run(0, &mut out), Ok(()));
    assert_eq!(dev.completion_counts(), (6, 0));
    // A silent controller still ends on the clock, through the wait.
    sim.st.borrow_mut().f.drop_io = true;
    assert_eq!(dev.read_run(0, &mut out), Err(StorageError::Device));
    assert!(dev.is_wedged());
}

// --- Runs written in flight (ADR-296) -------------------------------------------------------------

fn write_pattern_run(
    dev: &mut Nvme<HostHal, &Sim>,
    start: usize,
    blocks: usize,
    salt: usize,
) -> Result<(), StorageError> {
    let data: Vec<_> = (0..blocks).map(|i| pattern(start + i + salt)).collect();
    dev.write_run(start, &data.iter().collect::<Vec<_>>())
}

/// Which blocks of `start..start + blocks` hold the `salt` pattern, read one command each.
fn landed(dev: &Nvme<HostHal, &Sim>, start: usize, blocks: usize, salt: usize) -> Vec<bool> {
    let mut one = [0u8; BLOCK_SIZE];
    (start..start + blocks)
        .map(|i| {
            dev.read_block(i, &mut one).expect("read");
            one == pattern(i + salt)
        })
        .collect()
}

#[test]
fn a_run_is_written_several_commands_to_a_doorbell_under_every_bound() {
    for (mdts, mqes, per, commands, doorbells) in
        [(0u8, 63u64, 8, 6, 2), (1, 63, 2, 24, 6), (0, 1, 8, 6, 6)]
    {
        let g = Geometry {
            mdts,
            mqes,
            ..Geometry::healthy(9, GATE_BLOCKS)
        };
        let f = Faults {
            reverse: true,
            ..Default::default()
        };
        let sim = Sim::new(g, f);
        let mut dev = patterned(&sim);
        write_pattern_run(&mut dev, 3, 48, 100).expect("run");
        {
            let s = sim.st.borrow();
            assert_eq!((s.io_commands, s.io_doorbells), (commands, doorbells));
            assert_eq!(s.pages, vec![per; commands]);
        }
        assert!(landed(&dev, 3, 48, 100).iter().all(|&b| b), "mdts {mdts}");
        assert!(landed(&dev, 0, 3, 0).iter().all(|&b| b), "before the run");
        assert!(landed(&dev, 51, 2, 0).iter().all(|&b| b), "after the run");
        assert!(sim.st.borrow().violations.is_empty());
    }
}

/// An error on the second of four commands: the run fails, the other three of its batch landed
/// (a torn run is not a prefix), and no later batch is posted.
#[test]
fn a_failed_write_command_tears_the_run_and_posts_nothing_more() {
    let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let mut dev = patterned(&sim);
    sim.st.borrow_mut().f.fail_nth = 2;
    assert_eq!(
        write_pattern_run(&mut dev, 0, 40, 100),
        Err(StorageError::Device)
    );
    assert!(!dev.is_wedged());
    assert_eq!(sim.st.borrow().io_commands, 4);
    let got = landed(&dev, 0, 40, 100);
    let want: Vec<bool> = (0..40).map(|i| i < 8 || (16..32).contains(&i)).collect();
    assert_eq!(got, want);
}

#[test]
fn a_lost_write_completion_wedges_and_an_unmarked_controller_is_not_written() {
    let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
    let mut dev = patterned(&sim);
    sim.st.borrow_mut().f.drop_nth = 2;
    assert_eq!(
        write_pattern_run(&mut dev, 0, 32, 100),
        Err(StorageError::Device)
    );
    assert!(dev.is_wedged());
    let doorbells = sim.st.borrow().io_doorbells;
    assert!(write_pattern_run(&mut dev, 0, 32, 100).is_err());
    assert!(dev.flush().is_err());
    assert_eq!(sim.st.borrow().io_doorbells, doorbells);

    let g = Geometry {
        scratch: false,
        ..Geometry::healthy(9, GATE_BLOCKS)
    };
    let sim = Sim::new(g, Faults::default());
    let mut dev = unsafe { Nvme::<HostHal, &Sim>::init(&sim) }
        .expect("init")
        .0;
    assert!(write_pattern_run(&mut dev, 0, 8, 100).is_err());
    assert_eq!(sim.st.borrow().io_commands, 0);
}

/// The journal over this driver, with each of its write commands failed in turn: recovery leaves
/// the old state or the new one.
#[test]
fn a_commit_torn_at_any_nvme_command_recovers_whole() {
    let updates = |v: u8| -> Vec<(usize, [u8; BLOCK_SIZE])> {
        (0..20)
            .map(|i| (DATA_START + i, [v + i as u8; BLOCK_SIZE]))
            .collect()
    };
    let (old, new) = (updates(1), updates(101));
    for nth in 1.. {
        let sim = Sim::new(Geometry::healthy(9, GATE_BLOCKS), Faults::default());
        let mut dev = unsafe { Nvme::<HostHal, &Sim>::init(&sim) }
            .expect("init")
            .0;
        Journal::new().commit(&mut dev, &old).expect("old");
        {
            let mut s = sim.st.borrow_mut();
            s.io_commands = 0;
            s.f.fail_nth = nth;
        }
        let res = Journal::new().commit(&mut dev, &new);
        sim.st.borrow_mut().f.fail_nth = 0;
        if res.is_ok() {
            assert!(nth > 7, "the sweep never reached the home writes");
            break;
        }
        Journal::new().recover(&mut dev).expect("recover");
        let holds = |want: &[(usize, [u8; BLOCK_SIZE])]| {
            let mut got = [0u8; BLOCK_SIZE];
            want.iter()
                .all(|(h, data)| dev.read_block(*h, &mut got).is_ok() && got == *data)
        };
        assert!(holds(&old) || holds(&new), "command {nth}: half applied");
    }
}
