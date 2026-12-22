//! Hosted proof of the display recovery (ADR-299) against a simulated virtio-gpu device that keeps
//! real state: a reset forgets its resources, backing and scanout, an unknown id is refused, and it
//! can stop answering at any command. The clock moves only when the driver reads it.

use kernel_core::virtioblk::{Transport, VirtioHal};
use kernel_core::virtiogpu::*;
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Bytes this thread has ever asked the heap for: the kernel's heap gives little back, so the
/// gross count is the one that matters.
struct Counting;
thread_local! {
    static ALLOCATED: Cell<usize> = const { Cell::new(0) };
    static CLOCK: Cell<u64> = const { Cell::new(0) };
}
// SAFETY: every request is the system allocator's, unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        ALLOCATED.with(|a| a.set(a.get() + l.size()));
        System.alloc(l)
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        System.dealloc(p, l)
    }
}
#[global_allocator]
static HEAP: Counting = Counting;

const PAGE: usize = 4096;
const MS: u64 = 1_000_000;
const SECOND: u64 = 1_000 * MS;
const RID: u32 = 11;
const W: u32 = 64;
const H: u32 = 32;

fn now() -> u64 {
    CLOCK.with(Cell::get)
}
fn advance(ns: u64) {
    CLOCK.with(|c| c.set(c.get() + ns));
}
fn frame() -> usize {
    frames(1)
}
/// `n` adjacent pages.
fn frames(n: usize) -> usize {
    let l = Layout::from_size_align(n * PAGE, PAGE).unwrap();
    // SAFETY: non-zero layout; leaked for the test's life (a device frame).
    unsafe { std::alloc::alloc_zeroed(l) as usize }
}

struct HostHal;
impl VirtioHal for HostHal {
    fn alloc_frame() -> Option<usize> {
        Some(frame())
    }
    fn barrier() {}
    fn now_ns() -> u64 {
        advance(MS);
        now()
    }
}

#[derive(Default)]
struct Dev {
    status: u32,
    desc: usize,
    avail: usize,
    used: usize,
    qsize: u16,
    seen: u16,
    used_idx: u16,
    /// Commands still answered before the device goes silent; `None` = it answers everything.
    answers_left: Option<u32>,
    /// What the device remembers. A reset forgets all of it.
    resource: Option<(u32, u32, u32)>,
    /// The attached runs, `(address, length)`; a fixed array so the device never allocates.
    backing: Option<[(u64, u32); 2]>,
    scanout: u32,
    transferred: Option<[u32; 4]>,
    flushed: Option<[u32; 4]>,
}

impl Dev {
    fn serve(&mut self) {
        match self.answers_left {
            Some(0) => return,
            Some(n) => self.answers_left = Some(n - 1),
            None => {}
        }
        // SAFETY: the rings and buffers are frames the driver handed this device.
        unsafe {
            let ring = (self.avail + 4) as *const u16;
            // A silent device's commands are never looked at again: take the newest.
            let idx = ((self.avail + 2) as *const u16).read_volatile();
            self.seen = idx.wrapping_sub(1);
            let head = ring.add((self.seen % self.qsize) as usize).read_volatile();
            let desc = |i: usize| (self.desc + 16 * i) as *const u64;
            let req = desc(head as usize).read_volatile() as *const u8;
            let next = ((self.desc + 16 * head as usize + 14) as *const u16).read_volatile();
            let resp = desc(next as usize).read_volatile() as *mut u32;
            let at = |o: usize| (req.add(o) as *const u32).read_unaligned();
            let known = |r: Option<(u32, u32, u32)>, id: u32| r.is_some_and(|r| r.0 == id);
            let rect = || [at(24), at(28), at(32), at(36)];
            let ok = match at(0) {
                CMD_RESOURCE_CREATE_2D => {
                    let fresh = self.resource.is_none();
                    self.resource = Some((at(24), at(32), at(36)));
                    fresh
                }
                CMD_RESOURCE_ATTACH_BACKING => {
                    let mut runs = [(0, 0); 2];
                    for (i, run) in runs.iter_mut().enumerate().take(at(28) as usize) {
                        let e = req.add(32 + 16 * i);
                        *run = (
                            (e as *const u64).read_unaligned(),
                            (e.add(8) as *const u32).read_unaligned(),
                        );
                    }
                    self.backing = Some(runs);
                    known(self.resource, at(24))
                }
                CMD_SET_SCANOUT => {
                    self.scanout = at(44);
                    known(self.resource, at(44))
                }
                CMD_TRANSFER_TO_HOST_2D => {
                    self.transferred = Some(rect());
                    known(self.resource, at(48)) && self.backing.is_some()
                }
                CMD_RESOURCE_FLUSH => {
                    self.flushed = Some(rect());
                    known(self.resource, at(40))
                }
                _ => false,
            };
            resp.write_volatile(if ok {
                RESP_OK_NODATA
            } else {
                RESP_ERR_INVALID_RESOURCE_ID
            });
            let elem = (self.used + 4 + 8 * (self.used_idx % self.qsize) as usize) as *mut u32;
            elem.write_volatile(head as u32);
            elem.add(1).write_volatile(24);
            self.used_idx = self.used_idx.wrapping_add(1);
            ((self.used + 2) as *mut u16).write_volatile(self.used_idx);
        }
    }
}

#[derive(Clone)]
struct Fake(Rc<RefCell<Dev>>);

impl Transport for Fake {
    fn identity(&self) -> (u32, u32) {
        (2, VIRTIO_ID_GPU)
    }
    unsafe fn device_features(&self, sel: u32) -> u32 {
        u32::from(sel == 1) // VIRTIO_F_VERSION_1 (bit 32)
    }
    unsafe fn set_driver_features(&self, _sel: u32, _value: u32) {}
    unsafe fn status(&self) -> u32 {
        self.0.borrow().status
    }
    unsafe fn set_status(&self, value: u32) {
        let mut d = self.0.borrow_mut();
        if value == 0 {
            (d.seen, d.used_idx, d.scanout) = (0, 0, 0);
            (d.resource, d.backing, d.transferred, d.flushed) = (None, None, None, None);
        }
        d.status = value;
    }
    unsafe fn select_queue(&self, _queue: u16) {}
    unsafe fn queue_num_max(&self) -> u32 {
        16
    }
    unsafe fn set_queue_num(&self, size: u32) {
        self.0.borrow_mut().qsize = size as u16;
    }
    unsafe fn set_queue_addrs(&self, desc: u64, avail: u64, used: u64) {
        let mut d = self.0.borrow_mut();
        (d.desc, d.avail, d.used) = (desc as usize, avail as usize, used as usize);
    }
    unsafe fn queue_ready(&self) {}
    unsafe fn notify(&self, _queue: u16) {
        self.0.borrow_mut().serve();
    }
    unsafe fn config_u64(&self, _off: usize) -> u64 {
        1 // one scanout
    }
}

type Gpu = VirtioGpu<HostHal, Fake>;

/// A device with one resource, backed and scanned out, as the desktop leaves it.
fn desktop() -> (Rc<RefCell<Dev>>, Gpu, usize) {
    let dev = Rc::new(RefCell::new(Dev::default()));
    // Pages 0 and 2 of three: two runs, so a replay that drops one shows.
    let page = frames(3);
    // SAFETY: the fake is a live device for the test.
    let gpu = unsafe {
        let mut gpu = Gpu::init(Fake(dev.clone())).expect("init");
        gpu.create_resource_2d(RID, W, H).unwrap();
        gpu.attach_backing(RID, &[page, page + 2 * PAGE]).unwrap();
        gpu.set_scanout(0, RID).unwrap();
        gpu
    };
    (dev, gpu, page)
}

fn tick(gpu: &mut Gpu) {
    // SAFETY: the fake is live and the backing pages are leaked.
    unsafe { gpu.recover_tick(0, RID) }
}

/// Stop the device after `answers` more commands and wedge the driver on a frame.
fn wedge(dev: &Rc<RefCell<Dev>>, gpu: &mut Gpu, answers: u32) {
    dev.borrow_mut().answers_left = Some(answers);
    let all = Rect::covering(W, H);
    // SAFETY: the fake is live.
    unsafe {
        if gpu.transfer_to_host_2d(RID, all).is_ok() {
            assert!(gpu.resource_flush(RID, all).is_err());
        }
    }
    assert!(gpu.is_wedged());
}

fn assert_restored(dev: &Rc<RefCell<Dev>>, gpu: &Gpu, page: usize) {
    let d = dev.borrow();
    assert!(!gpu.is_wedged());
    assert_eq!(d.resource, Some((RID, W, H)));
    let run = |p: usize| (p as u64, PAGE as u32);
    assert_eq!(
        d.backing,
        Some([run(page), run(page + 2 * PAGE)]),
        "the same backing runs"
    );
    assert_eq!(d.scanout, RID);
    assert_eq!(d.transferred, Some([0, 0, W, H]), "the whole frame");
    assert_eq!(d.flushed, Some([0, 0, W, H]));
}

#[test]
fn a_silent_device_is_recovered_whichever_command_it_stopped_at() {
    // Frame steps: the device goes silent at the transfer (0) and at the flush (1). Recovery steps:
    // then again at create, attach, scanout, transfer and flush (0..5) of the first attempt.
    for frame_step in 0..2 {
        for recovery_step in 0..5 {
            let (dev, mut gpu, page) = desktop();
            let regions = gpu.live_dma_regions();
            wedge(&dev, &mut gpu, frame_step);
            tick(&mut gpu); // schedules
            dev.borrow_mut().answers_left = Some(recovery_step);
            advance(RECOVERY_BACKOFF_FIRST_NS);
            tick(&mut gpu);
            assert!(gpu.is_wedged(), "step {recovery_step}");
            assert_eq!(gpu.recoveries(), 0);
            dev.borrow_mut().answers_left = None;
            advance(2 * RECOVERY_BACKOFF_FIRST_NS);
            tick(&mut gpu);
            assert_eq!(gpu.recoveries(), 1);
            assert_eq!(gpu.live_dma_regions(), regions);
            assert_restored(&dev, &gpu, page);
        }
    }
}

#[test]
fn a_dead_device_costs_one_short_wait_per_back_off_and_no_memory() {
    let (dev, mut gpu, page) = desktop();
    let regions = gpu.live_dma_regions();
    wedge(&dev, &mut gpu, 0);
    let before = ALLOCATED.with(Cell::get);
    tick(&mut gpu);
    let (mut attempts, mut spent_max, mut last) = (0u64, 0, now());
    let mut gaps = [0u64; 8];
    // Ten minutes of 10 ms ticks.
    for _ in 0..60_000 {
        advance(10 * MS);
        let (sent, start) = (gpu.cmds_sent(), now());
        tick(&mut gpu);
        if gpu.cmds_sent() != sent {
            assert_eq!(gpu.cmds_sent(), sent + 1, "the first silence ends it");
            spent_max = spent_max.max(now() - start);
            if let Some(g) = gaps.get_mut(attempts as usize) {
                *g = start - last;
            }
            (attempts, last) = (attempts + 1, now());
        }
    }
    assert_eq!(ALLOCATED.with(Cell::get), before, "bytes allocated");
    assert_eq!(gpu.live_dma_regions(), regions);
    assert!(spent_max <= RECOVERY_BUDGET_NS + 5 * MS, "{spent_max}");
    // 1, 2, 4, 8, 16 s, then every 30 s.
    for (i, gap) in gaps.iter().enumerate() {
        let want = (SECOND << i).min(RECOVERY_BACKOFF_MAX_NS);
        assert!(gap.abs_diff(want) < SECOND / 10, "gap {i}: {gap}");
    }
    assert!((20..30).contains(&attempts), "{attempts}");
    assert!(gpu.is_wedged());
    // A wedge part-way through an attempt, many times over, allocates nothing either.
    for step in (0..5).cycle().take(50) {
        dev.borrow_mut().answers_left = Some(step);
        advance(RECOVERY_BACKOFF_MAX_NS);
        tick(&mut gpu);
        assert!(gpu.is_wedged());
    }
    assert_eq!(ALLOCATED.with(Cell::get), before, "bytes allocated");
    dev.borrow_mut().answers_left = None;
    advance(RECOVERY_BACKOFF_MAX_NS);
    tick(&mut gpu);
    assert_restored(&dev, &gpu, page);
}

#[test]
fn a_device_that_wedges_again_soon_keeps_the_back_off_and_the_short_budget() {
    let (dev, mut gpu, _) = desktop();
    let recover = |gpu: &mut Gpu, wait: u64| {
        tick(gpu);
        advance(wait - SECOND / 10);
        tick(gpu);
        assert!(gpu.is_wedged(), "not before {wait} ns");
        dev.borrow_mut().answers_left = None;
        advance(SECOND / 5);
        tick(gpu);
        assert!(!gpu.is_wedged());
    };
    wedge(&dev, &mut gpu, 0);
    recover(&mut gpu, SECOND);
    let start = now();
    wedge(&dev, &mut gpu, 0);
    assert!(
        now() - start <= RECOVERY_BUDGET_NS + 5 * MS,
        "short budget on probation"
    );
    recover(&mut gpu, 2 * SECOND);
    advance(RECOVERY_SETTLE_NS);
    tick(&mut gpu);
    let start = now();
    wedge(&dev, &mut gpu, 0);
    assert!(now() - start > SECOND, "the normal budget again");
    recover(&mut gpu, SECOND);
    assert_eq!(gpu.recoveries(), 3);
}

#[test]
fn an_unanswered_attach_leaves_no_registration_behind() {
    let dev = Rc::new(RefCell::new(Dev::default()));
    // SAFETY: the fake is live for the test.
    unsafe {
        let mut gpu = Gpu::init(Fake(dev.clone())).expect("init");
        gpu.create_resource_2d(RID, W, H).unwrap();
        let regions = gpu.live_dma_regions();
        dev.borrow_mut().answers_left = Some(0);
        assert_eq!(gpu.attach_backing(RID, &[frame()]), Err(GpuError::Timeout));
        assert_eq!(gpu.live_dma_regions(), regions);
    }
}
