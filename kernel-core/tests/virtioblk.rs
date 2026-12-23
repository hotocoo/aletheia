//! Host proofs for the shared block-device suite (REQ-DRV-004, ADR-036), plus the
//! ALET-P1-019 driver-depth proofs: a host-side virtio-mmio DEVICE MODEL that can LIE.
//!
//! The MMIO/virtqueue half of kernel_core::virtioblk needs a real transport, which the
//! aarch64 and RISC-V VM gates provide against QEMU's honest device. The proofs below go
//! further: a synchronous mock transport runs the DEVICE side itself and is programmed to
//! MISBEHAVE - short completions, lying used-ring ids and lengths, garbage status bytes,
//! silent devices - so the driver's responses are held to their contract on the host, where
//! an exhaustive sweep costs nothing.

use kernel_core::storage::{BlockDevice, MemBlockDevice, StorageError, BLOCK_SIZE};
use kernel_core::virtioblk::{device_suite, InitReport, Transport, VirtioBlk, VirtioHal};
use kernel_core::virtioblk::{IN_FLIGHT, RUN_BLOCKS, SECTORS_PER_BLOCK, SECTOR_SIZE};
use std::cell::{Cell, RefCell};
extern crate alloc;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Capacity of the mock medium, in 512-byte sectors (a 1 MiB disk).
const CAP: u64 = 2048;

/// The geometry both VM gates attach: a 1 MiB image = 2048 sectors = 256 blocks.
const GATE_BLOCKS: usize = 256;

#[test]
fn the_sector_geometry_matches_a_4_kib_block() {
    assert_eq!(SECTOR_SIZE, 512);
    assert_eq!(SECTORS_PER_BLOCK, 8);
    assert_eq!(SECTORS_PER_BLOCK as usize * SECTOR_SIZE, BLOCK_SIZE);
    assert_eq!(1024 * 1024 / BLOCK_SIZE, GATE_BLOCKS);
}
#[test]
fn the_shared_suite_proves_seventeen_invariants_over_a_device() {
    let dev = MemBlockDevice::new(GATE_BLOCKS);
    let mut seen: alloc::vec::Vec<(usize, alloc::string::String)> = alloc::vec![];
    let n = device_suite(dev, GATE_BLOCKS, |i, passed, name| {
        assert!(passed, "invariant {i} failed: {name}");
        seen.push((i, alloc::string::String::from(name)));
    })
    .expect("every invariant holds over a well-behaved device");

    assert_eq!(
        n, 25,
        "the suite's invariant count changed - update both VM gates"
    );
    assert_eq!(seen.len(), 25);
    for (idx, (i, _)) in seen.iter().enumerate() {
        assert_eq!(*i, idx + 1, "invariant numbering has a gap at {i}");
    }
    assert!(seen[0].1.starts_with("virtio-blk: device discovered"));
    assert!(
        seen[5].1.starts_with("fs: "),
        "group 6 should be the filesystem: {}",
        seen[5].1
    );
    assert!(seen[21].1.starts_with("fs: "));
    assert!(
        seen[22]
            .1
            .contains("a run read answers what block reads answer")
            && seen[23].1.contains("runs in flight behind one doorbell")
            && seen[24].1.contains("capability-gated I/O")
    );
}

#[test]
fn a_device_of_the_wrong_geometry_is_refused_before_any_data_is_trusted() {
    let dev = MemBlockDevice::new(GATE_BLOCKS / 2);
    let mut last = 0usize;
    let err = device_suite(dev, GATE_BLOCKS, |i, _, _| last = i)
        .expect_err("a mis-sized device must be refused");
    assert_eq!(
        err.0, 2,
        "geometry must be the SECOND invariant, before any I/O"
    );
    assert!(err.1.contains("capacity"), "wrong invariant: {}", err.1);
    assert_eq!(last, 2, "the failing invariant must still be logged");
}

#[test]
fn a_device_too_small_for_the_journal_fails_closed_rather_than_writing_past_its_end() {
    let dev = MemBlockDevice::new(4);
    let err = device_suite(dev, 4, |_, _, _| {}).expect_err("a device this small cannot pass");
    assert!(err.0 >= 1);
}
// ---------------------------------------------------------------------------
// The host-side virtio-mmio DEVICE MODEL (ALET-P1-019): registers from an array,
// a synchronous notify() that runs the whole device side, and a programmable
// Faults record so a test can make the device LIE in exactly one way at a time.
// ---------------------------------------------------------------------------

const PAGE: usize = 4096;

/// Host stand-in for the CPU seam: a leaked, zeroed, page-aligned buffer IS a
/// DMA-able identity-mapped frame inside a hosted process (VA == PA trivially).
struct HostHal;

thread_local! {
    /// Frames this test's driver asked for.
    static FRAMES: Cell<usize> = const { Cell::new(0) };
}

// The host stand-in's clock: a counter that advances by `HOST_CLOCK_STEP_NS` every time the driver
// looks at it, so a test can decide how much "time" one poll costs - and prove the completion
// wait is bounded by the clock and not by how many times the driver looked (ADR-150). Thread-local
// on purpose: the harness runs tests in parallel, and a clock shared between them would be
// advanced by every other test's polls.
thread_local! {
    static HOST_CLOCK_NS: AtomicU64 = const { AtomicU64::new(0) };
    static HOST_CLOCK_STEP_NS: AtomicU64 = const { AtomicU64::new(1_000) };
}

fn host_clock_step(step_ns: u64) {
    HOST_CLOCK_STEP_NS.with(|s| s.store(step_ns, Ordering::Relaxed));
}

fn host_clock_now() -> u64 {
    HOST_CLOCK_NS.with(|c| c.load(Ordering::Relaxed))
}

impl VirtioHal for HostHal {
    fn now_ns() -> u64 {
        let step = HOST_CLOCK_STEP_NS.with(|s| s.load(Ordering::Relaxed));
        HOST_CLOCK_NS.with(|c| c.fetch_add(step, Ordering::Relaxed))
    }
    fn alloc_frame() -> Option<usize> {
        FRAMES.with(|c| c.set(c.get() + 1));
        unsafe {
            let layout = std::alloc::Layout::from_size_align(PAGE, PAGE).unwrap();
            let p = std::alloc::alloc_zeroed(layout);
            if p.is_null() {
                None
            } else {
                Some(p as usize)
            }
        }
    }
    fn barrier() {}
}

/// What the emulated device may do WRONG this run. Every field is one named
/// malformation: a silent device, a completion for another descriptor's request,
/// a short/padded completion byte-count, or a garbage status byte.
#[derive(Clone, Default)]
struct Faults {
    skip_completion: bool,
    id_lie: Option<u32>,
    used_len: Option<u32>,
    status_byte: Option<u8>,
    /// Publish the batch's completions last-first (honest: a device may finish in any order).
    reverse: bool,
    /// Answer the batch's first request twice, in place of its last one.
    duplicate: bool,
    /// Report the `n`th completion of a batch one byte short.
    short_nth: Option<usize>,
    /// Fail the `n`th request of a batch with IOERR and move none of its bytes.
    fail_nth: Option<usize>,
    /// Service the whole batch but never publish its last completion.
    lose_last: bool,
    /// The status register never reads back 0 after a reset.
    stuck_reset: bool,
    /// The device stops offering FLUSH.
    drop_flush: bool,
}

struct MockDev {
    /// Mutable device state, behind a RefCell: the Transport trait takes &self
    /// for reads, and the device mutates itself while serving them.
    st: RefCell<MockState>,
    faults: SharedFaults,
    /// How many times the driver rang the doorbell.
    notifies: Rc<Cell<u32>>,
    /// How many times the driver bound the queue's interrupt.
    binds: Rc<Cell<u32>>,
}

struct MockState {
    regs: [u32; 64],
    feat_lo: u32,
    feat_hi: u32,
    cfg_capacity: u64,
    q: Option<(usize, usize, usize)>, // desc, avail, used
    qsize: u32,
    qmax: u32,
    disk: Vec<u8>,
    dev_avail: u16,
    dev_used: u16,
}

type SharedFaults = Rc<RefCell<Faults>>;

impl MockDev {
    fn rd16(a: usize) -> u16 {
        unsafe { (a as *const u16).read_volatile() }
    }
    fn wr8(a: usize, v: u8) {
        unsafe { (a as *mut u8).write_volatile(v) }
    }
    fn rd32(a: usize) -> u32 {
        unsafe { (a as *const u32).read_volatile() }
    }
    fn wr32(a: usize, v: u32) {
        unsafe { (a as *mut u32).write_volatile(v) }
    }
    fn wr16(a: usize, v: u16) {
        unsafe { (a as *mut u16).write_volatile(v) }
    }

    fn new(capacity_sectors: u64, faults: SharedFaults, qmax: u32) -> Self {
        MockDev {
            st: RefCell::new(MockState {
                regs: [0; 64],
                feat_lo: 1 << 9, // VIRTIO_BLK_F_FLUSH offered
                feat_hi: 1,      // VIRTIO_F_VERSION_1 (bit 0 of the high half)
                cfg_capacity: capacity_sectors,
                q: None,
                qsize: 8,
                qmax,
                disk: vec![0u8; capacity_sectors as usize * 512],
                dev_avail: 0,
                dev_used: 0,
            }),
            faults,
            notifies: Rc::new(Cell::new(0)),
            binds: Rc::new(Cell::new(0)),
        }
    }
}

/// The queue size QEMU's virtio-blk offers is far above what the driver asks for.
const QMAX_ROOMY: u32 = 256;

fn mk_driver(
    capacity_sectors: u64,
    faults: SharedFaults,
) -> (VirtioBlk<HostHal, MockDev>, InitReport, SharedFaults) {
    let (blk, report, _n) = mk_driver_q(capacity_sectors, faults.clone(), QMAX_ROOMY);
    (blk, report, faults)
}

/// A driver over a device offering at most `qmax` queue entries; also hands back the doorbell
/// counter.
fn mk_driver_q(
    capacity_sectors: u64,
    faults: SharedFaults,
    qmax: u32,
) -> (VirtioBlk<HostHal, MockDev>, InitReport, Rc<Cell<u32>>) {
    let dev = MockDev::new(capacity_sectors, faults, qmax);
    let notifies = dev.notifies.clone();
    let (blk, report) = unsafe { VirtioBlk::init(dev) }.expect("mock device inits");
    (blk, report, notifies)
}
impl Transport for MockDev {
    fn identity(&self) -> (u32, u32) {
        let s = self.st.borrow();
        // Version register at 0x004, DeviceId at 0x008 (virtio-mmio v2 layout);
        // register offsets are word-addressed in the regs array.
        let version = s.regs[0x004 >> 2];
        let device_id = s.regs[0x008 >> 2];
        (version, device_id)
    }
    unsafe fn device_features(&self, sel: u32) -> u32 {
        let s = self.st.borrow();
        if sel == 0 && self.faults.borrow().drop_flush {
            0
        } else if sel == 0 {
            s.feat_lo
        } else {
            s.feat_hi
        }
    }
    unsafe fn set_driver_features(&self, _sel: u32, _value: u32) {}
    unsafe fn status(&self) -> u32 {
        self.st.borrow().regs[0x070 / 4]
    }
    unsafe fn set_status(&self, value: u32) {
        let mut s = self.st.borrow_mut();
        s.regs[0x070 / 4] = value;
        if value == 0 && self.faults.borrow().stuck_reset {
            s.regs[0x070 / 4] = 0x40; // DEVICE_NEEDS_RESET
        }
        if value == 0 {
            // A device reset forgets where it was in the rings, as real hardware does.
            s.dev_avail = 0;
            s.dev_used = 0;
        }
    }
    unsafe fn select_queue(&self, _queue: u16) {}
    unsafe fn configure_queue_interrupt(&self, _queue: u16, _vector: u16) -> bool {
        self.binds.set(self.binds.get() + 1);
        true
    }
    unsafe fn queue_num_max(&self) -> u32 {
        self.st.borrow().qmax
    }
    unsafe fn set_queue_num(&self, size: u32) {
        self.st.borrow_mut().qsize = size;
    }
    unsafe fn set_queue_addrs(&self, desc: u64, avail: u64, used: u64) {
        let mut s = self.st.borrow_mut();
        s.q = Some((desc as usize, avail as usize, used as usize));
    }
    unsafe fn queue_ready(&self) {}
    unsafe fn config_u64(&self, _off: usize) -> u64 {
        self.st.borrow().cfg_capacity
    }

    // THE DEVICE SIDE: consume EVERY avail entry published since the last doorbell, walk each
    // chain (header, any number of data buffers, status), service the data against the backing
    // medium, write each status byte, then publish the used-ring entries - honouring this run's
    // programmed fault.
    unsafe fn notify(&self, _queue: u16) {
        self.notifies.set(self.notifies.get() + 1);
        let f = self.faults.borrow().clone();
        if f.skip_completion {
            // A silent device never advances used.idx: the driver's poll bound fires.
            return;
        }
        let mut s = self.st.borrow_mut();
        let (desc, avail, used) = match s.q {
            Some(q) => q,
            None => return,
        };

        fn rd_desc(desc: usize, i: usize) -> (u64, u32, u16, u16) {
            unsafe {
                let base = desc + i * 16;
                (
                    (base as *const u64).read_volatile(),
                    (base as *const u32).add(2).read_volatile(),
                    (base as *const u16).add(6).read_volatile(),
                    (base as *const u16).add(7).read_volatile(),
                )
            }
        }

        let mut done: Vec<(u32, u32)> = vec![];
        let avail_idx = MockDev::rd16(avail + 2);
        while s.dev_avail != avail_idx {
            let head = MockDev::rd16(avail + 4 + 2 * (s.dev_avail % s.qsize as u16) as usize);
            s.dev_avail = s.dev_avail.wrapping_add(1);

            let (h_addr_u64, _, _, mut next) = rd_desc(desc, head as usize);
            let h_addr = h_addr_u64 as usize;
            let rtype = MockDev::rd32(h_addr);
            let mut sector_bytes = [0u8; 8];
            for (i, sb) in sector_bytes.iter_mut().enumerate() {
                *sb = ((h_addr + 8 + i) as *const u8).read_volatile();
            }
            let sector = u64::from_le_bytes(sector_bytes) as usize;

            // Classify by CHAIN POSITION: every descriptor between the header and the last is a
            // data buffer, in order; the LAST is always the one-byte status.
            let mut data: Vec<usize> = vec![];
            let mut status_addr = 0usize;
            while next != 0 {
                let (addr, _len, flags, nxt) = rd_desc(desc, next as usize);
                if nxt == 0 {
                    status_addr = addr as usize;
                } else {
                    // VIRTIO 1.1 5.2.6: a buffer is device-writable exactly for a read.
                    assert_eq!(flags & 2 != 0, rtype == 0, "data descriptor direction");
                    data.push(addr as usize);
                }
                next = nxt;
            }

            let fails = f.fail_nth == Some(done.len());
            for (k, &d) in data.iter().enumerate().filter(|_| !fails) {
                let at = sector * 512 + k * BLOCK_SIZE;
                for i in 0..BLOCK_SIZE {
                    if rtype == 1 {
                        s.disk[at + i] = ((d + i) as *const u8).read_volatile();
                    } else if rtype == 0 {
                        ((d + i) as *mut u8).write_volatile(s.disk[at + i]);
                    }
                }
            }

            let status = if fails {
                1
            } else {
                f.status_byte.unwrap_or(VIRTIO_S_OK)
            };
            MockDev::wr8(status_addr, status);
            // The completion length a device HONESTLY reports is the status byte plus every
            // data buffer for a READ - unless a fault overrides it.
            let honest_len = if rtype == 0 {
                (data.len() * BLOCK_SIZE) as u32 + 1
            } else {
                1
            };
            done.push((
                f.id_lie.unwrap_or(head as u32),
                f.used_len.unwrap_or(honest_len),
            ));
        }

        if let Some(k) = f.short_nth.filter(|&k| k < done.len()) {
            done[k].1 -= 1;
        }
        if f.duplicate && done.len() > 1 {
            let last = done.len() - 1;
            done[last] = done[0];
        }
        if f.reverse {
            done.reverse();
        }
        if f.lose_last {
            done.pop();
        }
        for (id, wlen) in done {
            let entry = used + 4 + 8 * (s.dev_used % s.qsize as u16) as usize;
            MockDev::wr32(entry, id);
            MockDev::wr32(entry + 4, wlen);
            s.dev_used = s.dev_used.wrapping_add(1);
        }
        MockDev::wr16(used + 2, s.dev_used);
    }
}

const VIRTIO_S_OK: u8 = 0;

#[test]
fn clean_round_trip_over_the_mock_device() {
    let (mut blk, _r, _f) = mk_driver(CAP, Rc::new(RefCell::new(Faults::default())));
    let pattern: [u8; BLOCK_SIZE] = core::array::from_fn(|i| (i * 7 + 3) as u8);
    blk.write_block(5, &pattern).expect("write");
    let mut buf = [0u8; BLOCK_SIZE];
    blk.read_block(5, &mut buf).expect("read");
    assert_eq!(buf, pattern);
}

#[test]
fn a_short_read_is_refused_and_never_touches_the_caller_buffer() {
    // THE partial-IO contract: a device that completes a READ having written
    // only HALF the block is an error - and the caller's buffer must hold
    // exactly what it held before, never half-old-half-garbage bytes.
    let faults = Rc::new(RefCell::new(Faults {
        used_len: Some((BLOCK_SIZE / 2 + 1) as u32),
        ..Default::default()
    }));
    let (blk, report, _f) = mk_driver(CAP, faults);
    assert!(report.flush_ok);

    let sentinel = [0xA5u8; BLOCK_SIZE];
    let mut buf = sentinel;
    match blk.read_block(3, &mut buf) {
        Err(StorageError::Device) => {}
        other => panic!("expected Err(Device), got {:?}", other.map(|_| ())),
    }
    assert!(
        buf == sentinel,
        "a refused short read must not write the buffer"
    );
}

#[test]
fn a_zero_length_completion_is_refused() {
    // The device wrote NOTHING - not even the status byte.
    let faults = Rc::new(RefCell::new(Faults {
        used_len: Some(0),
        ..Default::default()
    }));
    let (blk, _r, _f) = mk_driver(CAP, faults);
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(1, &mut buf),
        Err(StorageError::Device)
    ));
}

#[test]
fn an_absurdly_large_completion_length_is_refused() {
    let faults = Rc::new(RefCell::new(Faults {
        used_len: Some(u32::MAX),
        ..Default::default()
    }));
    let (blk, _r, _f) = mk_driver(CAP, faults);
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(2, &mut buf),
        Err(StorageError::Device)
    ));
}

#[test]
fn garbage_status_is_refused_even_with_an_exact_byte_count() {
    // Right LENGTH, nonsense status byte: length alone must never be mistaken
    // for success.
    let faults = Rc::new(RefCell::new(Faults {
        status_byte: Some(0x7f),
        ..Default::default()
    }));
    let (blk, _r, _f) = mk_driver(CAP, faults);
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(4, &mut buf),
        Err(StorageError::Device)
    ));
}

#[test]
fn a_completion_for_another_descriptor_is_refused() {
    // The used-ring entry names descriptor 5 while this driver posted head 0: a
    // completion for a request nobody made must be refused before the status
    // byte is believed.
    let faults = Rc::new(RefCell::new(Faults {
        id_lie: Some(5),
        ..Default::default()
    }));
    let (blk, _r, _f) = mk_driver(CAP, faults);
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(6, &mut buf),
        Err(StorageError::Device)
    ));
}

#[test]
fn a_flush_completion_with_the_wrong_byte_count_is_refused() {
    // FLUSH chains carry no data descriptor: the honest completion writes one
    // byte. Two means the device padded it - refuse.
    let faults = Rc::new(RefCell::new(Faults {
        used_len: Some(2),
        ..Default::default()
    }));
    let (mut blk, _r, _f) = mk_driver(CAP, faults);
    assert!(matches!(blk.flush(), Err(StorageError::Device)));
}

#[test]
fn sub_sector_requests_are_refused_at_the_api_boundary() {
    // The BlockDevice seam is block-granular BY CONTRACT: partial-block calls
    // get named refusals before any descriptor exists. And out-of-range block
    // numbers are refused by the geometry check.
    let (mut blk, _r, _f) = mk_driver(CAP, Rc::new(RefCell::new(Faults::default())));
    let mut small = [0u8; 100];
    assert!(matches!(
        blk.read_block(0, &mut small),
        Err(StorageError::BadBlockSize)
    ));
    let big = [0u8; BLOCK_SIZE * 2];
    assert!(matches!(
        blk.write_block(0, &big),
        Err(StorageError::BadBlockSize)
    ));
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(9999, &mut buf),
        Err(StorageError::OutOfRange)
    ));
}

#[test]
fn a_silent_device_hits_the_time_bound_and_still_returns() {
    let faults = Rc::new(RefCell::new(Faults {
        skip_completion: true,
        ..Default::default()
    }));
    let (mut blk, _r, _f) = mk_driver(CAP, faults);
    assert_eq!(
        blk.completion_budget_ns(),
        kernel_core::virtioblk::SUBMIT_BUDGET_NS,
        "the default budget is the twenty seconds the contract names"
    );
    // A millisecond of budget at a microsecond per look: about a thousand looks, then a refusal.
    blk.set_completion_budget_ns(1_000_000);
    host_clock_step(1_000);
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(0, &mut buf),
        Err(StorageError::Device)
    ));
}

/// The bound is the CLOCK. With a clock that leaps past the whole budget on its first tick, a
/// silent device is refused after a single look; a spin count of one could never be a budget, so
/// the refusal can only have come from the time.
#[test]
fn the_completion_bound_is_measured_on_the_clock_not_in_looks() {
    let faults = Rc::new(RefCell::new(Faults {
        skip_completion: true,
        ..Default::default()
    }));
    let (mut blk, _r, _f) = mk_driver(CAP, faults);
    blk.set_completion_budget_ns(1_000_000_000);
    host_clock_step(2_000_000_000);
    let before = host_clock_now();
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(0, &mut buf),
        Err(StorageError::Device)
    ));
    let looks = (host_clock_now() - before) / 2_000_000_000;
    assert!(
        looks <= 3,
        "a clock past its budget must end the wait at once, not after {looks} looks"
    );
    host_clock_step(1_000);
}
#[test]
fn a_fuzzed_completion_surface_never_yields_data_without_an_exact_match() {
    // A seeded sweep over the malformation matrix: under EVERY malformed mode
    // both the write and the read must surface Err(Device), and only an EXACT
    // honest completion may fill the caller buffer.
    let mut state: u64 = 0x1234_5678_9abc_def0;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for iter in 0..400usize {
        let pick = next() % 6;
        let faults = match pick {
            0 => Faults {
                used_len: Some((next() % 4096) as u32),
                ..Default::default()
            },
            1 => Faults {
                status_byte: Some((next() % 256) as u8),
                ..Default::default()
            },
            2 => Faults {
                id_lie: Some((next() % 16) as u32),
                ..Default::default()
            },
            3 => Faults {
                skip_completion: true,
                ..Default::default()
            },
            4 => Faults {
                used_len: Some(0),
                status_byte: Some(0x60),
                ..Default::default()
            },
            _ => Faults::default(), // honest completion: must SUCCEED
        };
        let honest = pick == 5;
        let f = Rc::new(RefCell::new(faults));
        let (mut blk, _r, _handle) = mk_driver(CAP, f.clone());
        let pattern: [u8; BLOCK_SIZE] =
            core::array::from_fn(|i| ((i as u64 + iter as u64) % 251) as u8);

        eprintln!("FUZZ iter={iter} pick={pick}");
        let wrote = blk.write_block(3, &pattern).is_ok();
        eprintln!("FUZZ iter={iter} wrote={wrote}");
        let mut buf = [0u8; BLOCK_SIZE]; // the zero sentinel a refused read must preserve
        let read_ok = blk.read_block(3, &mut buf).is_ok();
        eprintln!("FUZZ iter={iter} read_ok={read_ok}");

        if honest {
            assert!(wrote && read_ok, "iter {iter}: the honest case must pass");
            assert_eq!(
                buf, pattern,
                "iter {iter}: honest read returned wrong bytes"
            );
        } else {
            // A fault may ACCIDENTALLY produce an honest completion (e.g. a
            // status override that lands on OK): such a run is simply a valid
            // completion and must carry the right bytes. What is FORBIDDEN is a
            // HALF-completed run - one op succeeding while the other refuses -
            // or a refused read leaving anything in the buffer.
            if wrote && read_ok {
                assert_eq!(
                    buf, pattern,
                    "iter {iter}: accepted completion returned wrong bytes"
                );
            } else {
                assert!(
                    !wrote && !read_ok,
                    "iter {iter}: a malformed run half-succeeded (wrote={wrote}, read_ok={read_ok})"
                );
                assert!(
                    buf.iter().all(|&b| b == 0),
                    "iter {iter}: refused reads leaked bytes into the buffer"
                );
            }
        }
    }
}

// ---- ADR-252: several requests in flight behind one doorbell ----------------------------------

/// Write `blocks` distinct blocks from `base` and hand back the bytes they hold.
fn seed(blk: &mut VirtioBlk<HostHal, MockDev>, base: usize, blocks: usize) -> Vec<u8> {
    let mut all = vec![0u8; blocks * BLOCK_SIZE];
    for (i, b) in all.chunks_mut(BLOCK_SIZE).enumerate() {
        b.iter_mut()
            .enumerate()
            .for_each(|(j, x)| *x = (i * 37 + j * 3 + 1) as u8);
        blk.write_block(base + i, b).expect("seed write");
    }
    all
}

#[test]
fn a_roomy_queue_carries_several_runs_behind_one_doorbell() {
    let (mut blk, report, notifies) =
        mk_driver_q(CAP, Rc::new(RefCell::new(Faults::default())), QMAX_ROOMY);
    assert_eq!(report.qsize as usize, IN_FLIGHT * (RUN_BLOCKS + 2));
    assert_eq!(blk.in_flight(), IN_FLIGHT);
    assert_eq!(blk.dma_regions(), kernel_core::virtioblk::DMA_REGIONS);

    let blocks = 2 * IN_FLIGHT * RUN_BLOCKS + 5; // two full batches and a short third
    let want = seed(&mut blk, 40, blocks);
    let before = notifies.get();
    let mut got = vec![0u8; blocks * BLOCK_SIZE];
    blk.read_run(40, &mut got).expect("run read");
    assert!(got == want, "the batched run read returned other bytes");
    assert_eq!(notifies.get() - before, 3, "one doorbell per batch");
}

#[test]
fn a_small_queue_still_reads_one_request_at_a_time() {
    let (mut blk, _r, notifies) = mk_driver_q(CAP, Rc::new(RefCell::new(Faults::default())), 8);
    assert_eq!(blk.in_flight(), 1);
    let want = seed(&mut blk, 40, 13);
    let before = notifies.get();
    let mut got = vec![0u8; 13 * BLOCK_SIZE];
    blk.read_run(40, &mut got).expect("run read");
    assert!(got == want);
    assert_eq!(notifies.get() - before, 3, "runs of 6, 6, 1");
}

#[test]
fn completions_in_any_order_are_matched_to_their_own_request() {
    let f = Rc::new(RefCell::new(Faults::default()));
    let (mut blk, _r, _n) = mk_driver_q(CAP, f.clone(), QMAX_ROOMY);
    let want = seed(&mut blk, 40, IN_FLIGHT * RUN_BLOCKS - 2); // last run short: lengths differ
    f.borrow_mut().reverse = true;
    let mut got = vec![0u8; want.len()];
    blk.read_run(40, &mut got)
        .expect("reordered completions are honest");
    assert!(got == want);
}

/// Every batch-level lie is refused, and the caller's buffer keeps what it held.
#[test]
fn a_lying_batch_is_refused_and_never_touches_the_caller_buffer() {
    let lies = [
        Faults {
            duplicate: true,
            ..Default::default()
        },
        Faults {
            short_nth: Some(2),
            ..Default::default()
        },
        Faults {
            id_lie: Some(1), // a data descriptor, never a head
            ..Default::default()
        },
        Faults {
            status_byte: Some(1),
            ..Default::default()
        },
        Faults {
            skip_completion: true,
            ..Default::default()
        },
    ];
    for (k, lie) in lies.into_iter().enumerate() {
        let f = Rc::new(RefCell::new(Faults::default()));
        let (mut blk, _r, _n) = mk_driver_q(CAP, f.clone(), QMAX_ROOMY);
        blk.set_completion_budget_ns(1_000_000);
        seed(&mut blk, 40, IN_FLIGHT * RUN_BLOCKS);
        *f.borrow_mut() = lie;
        let mut got = vec![0xA5u8; IN_FLIGHT * RUN_BLOCKS * BLOCK_SIZE];
        assert_eq!(
            blk.read_run(40, &mut got),
            Err(StorageError::Device),
            "lie {k} was accepted"
        );
        assert!(got.iter().all(|&b| b == 0xA5), "lie {k} leaked bytes");
        host_clock_step(2_000_000);
    }
}

// ---- ADR-260: a platform completion wait ---------------------------------------------------------

static WAITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A platform wait that never sleeps on a ready condition and counts the looks it was asked for.
fn counting_wait(ready: &dyn Fn() -> bool) {
    if !ready() {
        WAITS.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn completions_are_counted_by_how_they_were_waited_for() {
    let (mut blk, _r, _f) = mk_driver(CAP, Rc::new(RefCell::new(Faults::default())));
    let b = [7u8; BLOCK_SIZE];
    blk.write_block(4, &b).expect("polled write");
    assert_eq!(blk.completion_counts(), (0, 1));
    blk.set_completion_wait(Some(counting_wait));
    let mut got = [0u8; BLOCK_SIZE];
    blk.read_block(4, &mut got).expect("waited read");
    assert_eq!(got, b);
    assert_eq!(blk.completion_counts(), (1, 1));
}

#[test]
fn a_silent_device_still_times_out_through_the_platform_wait() {
    let (mut blk, _r, _f) = mk_driver(
        CAP,
        Rc::new(RefCell::new(Faults {
            skip_completion: true,
            ..Default::default()
        })),
    );
    blk.set_completion_budget_ns(5_000_000);
    blk.set_completion_wait(Some(counting_wait));
    let before = WAITS.load(Ordering::Relaxed);
    let mut got = [0u8; BLOCK_SIZE];
    assert_eq!(blk.read_block(4, &mut got), Err(StorageError::Device));
    assert!(
        WAITS.load(Ordering::Relaxed) > before,
        "the wait was asked, and the bound still fired"
    );
    host_clock_step(1_000);
}

/// A batch that timed out may still be answered late: until a reset, the driver must not take
/// that late answer (or the device's late DMA into the shared data frame) for a new request's.
#[test]
fn after_a_timeout_every_request_refuses_until_a_reset() {
    let faults = Rc::new(RefCell::new(Faults {
        skip_completion: true,
        ..Default::default()
    }));
    let (mut blk, _r, _f) = mk_driver(CAP, faults.clone());
    blk.set_completion_budget_ns(1_000_000);
    host_clock_step(1_000);
    let mut buf = [0u8; BLOCK_SIZE];
    assert!(matches!(
        blk.read_block(0, &mut buf),
        Err(StorageError::Device)
    ));

    faults.borrow_mut().skip_completion = false;
    assert!(
        matches!(blk.read_block(0, &mut buf), Err(StorageError::Device)),
        "a healthy-looking device is still refused while a request may be in flight"
    );
    blk.reset().unwrap();
    let data = [0x5au8; BLOCK_SIZE];
    blk.write_block(3, &data).unwrap();
    blk.read_block(3, &mut buf).unwrap();
    assert_eq!(buf, data);
}

// ---- ADR-318: a run write with several requests in flight ----------------------------------------

/// Two full batches and a short third.
const RUN_WRITE_BLOCKS: usize = 2 * IN_FLIGHT * RUN_BLOCKS + 5;

fn distinct(blocks: usize, salt: usize) -> Vec<[u8; BLOCK_SIZE]> {
    (0..blocks)
        .map(|i| core::array::from_fn(|j| (i * 41 + j * 5 + salt) as u8))
        .collect()
}

fn on_disk(blk: &mut VirtioBlk<HostHal, MockDev>, base: usize, blocks: usize) -> Vec<bool> {
    let new = distinct(blocks, 9);
    (0..blocks)
        .map(|i| {
            let mut one = [0u8; BLOCK_SIZE];
            blk.read_block(base + i, &mut one).expect("read back");
            one == new[i]
        })
        .collect()
}

fn write_new(blk: &mut VirtioBlk<HostHal, MockDev>, base: usize) -> Result<(), StorageError> {
    let new = distinct(RUN_WRITE_BLOCKS, 9);
    let refs: Vec<&[u8; BLOCK_SIZE]> = new.iter().collect();
    blk.write_run(base, &refs)
}

#[test]
fn a_run_write_rings_once_per_batch_and_lands_in_any_completion_order() {
    for (qmax, reverse, doorbells) in [(QMAX_ROOMY, false, 3), (QMAX_ROOMY, true, 3), (8, false, 9)]
    {
        let f = Rc::new(RefCell::new(Faults {
            reverse,
            ..Default::default()
        }));
        let (mut blk, _r, notifies) = mk_driver_q(CAP, f, qmax);
        write_new(&mut blk, 40).expect("run write");
        assert_eq!(notifies.get(), doorbells);
        assert!(on_disk(&mut blk, 40, RUN_WRITE_BLOCKS).iter().all(|&x| x));
    }
}

#[test]
fn a_run_write_off_the_device_is_refused_before_any_request() {
    let (mut blk, _r, notifies) =
        mk_driver_q(CAP, Rc::new(RefCell::new(Faults::default())), QMAX_ROOMY);
    let new = distinct(2, 9);
    let refs: Vec<&[u8; BLOCK_SIZE]> = new.iter().collect();
    for start in [blk.num_blocks() - 1, usize::MAX] {
        assert_eq!(blk.write_run(start, &refs), Err(StorageError::OutOfRange));
    }
    assert_eq!(blk.write_run(0, &[]), Ok(()));
    assert_eq!(notifies.get(), 0);
}

#[test]
fn a_refused_request_in_a_run_write_leaves_a_subset_and_posts_no_further_batch() {
    let f = Rc::new(RefCell::new(Faults {
        fail_nth: Some(1),
        ..Default::default()
    }));
    let (mut blk, _r, notifies) = mk_driver_q(CAP, f.clone(), QMAX_ROOMY);
    assert_eq!(write_new(&mut blk, 40), Err(StorageError::Device));
    assert_eq!(notifies.get(), 1, "a failed batch posts nothing further");
    assert!(!blk.is_wedged(), "every request was answered");
    *f.borrow_mut() = Faults::default();
    let landed = on_disk(&mut blk, 40, RUN_WRITE_BLOCKS);
    for (i, &l) in landed.iter().enumerate() {
        let want = i < IN_FLIGHT * RUN_BLOCKS && i / RUN_BLOCKS != 1;
        assert_eq!(l, want, "block {i}");
    }
}

#[test]
fn a_lying_or_lost_completion_of_a_run_write_wedges_the_driver() {
    let lies = [
        Faults {
            id_lie: Some(1),
            ..Default::default()
        },
        Faults {
            duplicate: true,
            ..Default::default()
        },
        Faults {
            lose_last: true,
            ..Default::default()
        },
    ];
    for (k, lie) in lies.into_iter().enumerate() {
        let f = Rc::new(RefCell::new(lie));
        let (mut blk, _r, notifies) = mk_driver_q(CAP, f.clone(), QMAX_ROOMY);
        blk.set_completion_budget_ns(1_000_000);
        assert_eq!(
            write_new(&mut blk, 40),
            Err(StorageError::Device),
            "lie {k}"
        );
        assert!(blk.is_wedged(), "lie {k}");
        assert_eq!(notifies.get(), 1, "lie {k}");
        *f.borrow_mut() = Faults::default();
        assert_eq!(write_new(&mut blk, 40), Err(StorageError::Device));
        assert_eq!(notifies.get(), 1, "a wedged driver rings nothing");
    }
}

// ---- ADR-319: a disk that keeps a request is reset --------------------------------------------

/// A driver, its faults and its doorbell and interrupt-binding counters.
type Rig = (
    VirtioBlk<HostHal, MockDev>,
    SharedFaults,
    Rc<Cell<u32>>,
    Rc<Cell<u32>>,
);

/// A [`Rig`] with recovery on.
fn recovering() -> Rig {
    let f = Rc::new(RefCell::new(Faults::default()));
    let dev = MockDev::new(CAP, f.clone(), QMAX_ROOMY);
    let (notifies, binds) = (dev.notifies.clone(), dev.binds.clone());
    let (mut blk, _r) = unsafe { VirtioBlk::<HostHal, _>::init(dev) }.expect("mock device inits");
    blk.set_completion_budget_ns(1_000_000);
    host_clock_step(1_000);
    blk.enable_recovery();
    (blk, f, notifies, binds)
}

fn silent() -> Faults {
    Faults {
        skip_completion: true,
        ..Faults::default()
    }
}

#[test]
fn a_read_left_with_the_device_is_failed_and_the_disk_comes_back_whole() {
    for lie in [
        silent(),
        Faults {
            id_lie: Some(1),
            ..Default::default()
        },
    ] {
        let (mut blk, f, _n, binds) = recovering();
        assert!(blk.bind_queue_interrupt(0));
        let held = (FRAMES.with(Cell::get), blk.dma_regions());
        blk.write_block(3, &[7; BLOCK_SIZE]).unwrap();
        *f.borrow_mut() = lie;
        let mut buf = [0u8; BLOCK_SIZE];
        assert_eq!(blk.read_block(3, &mut buf), Err(StorageError::Device));
        assert_eq!(buf, [0; BLOCK_SIZE], "the failed read is not retried");
        assert!(!blk.is_wedged() && !blk.is_read_only());
        assert_eq!(
            (FRAMES.with(Cell::get), blk.dma_regions()),
            held,
            "a recovery takes no frame"
        );
        assert_eq!(binds.get(), 2, "the reset device is bound again");
        *f.borrow_mut() = Faults::default();
        blk.read_block(3, &mut buf).unwrap();
        assert_eq!(buf, [7; BLOCK_SIZE]);
        blk.write_block(4, &buf).unwrap();
        blk.flush().unwrap();
    }
}

#[test]
fn a_write_or_flush_left_with_the_device_leaves_the_disk_read_only() {
    type Op = fn(&mut VirtioBlk<HostHal, MockDev>) -> Result<(), StorageError>;
    let ops: [Op; 3] = [
        |b| b.write_block(3, &[9; BLOCK_SIZE]),
        |b| b.write_run(3, &[&[9; BLOCK_SIZE]]),
        |b| b.flush(),
    ];
    for op in ops {
        let (mut blk, f, notifies, _b) = recovering();
        blk.write_block(3, &[7; BLOCK_SIZE]).unwrap();
        *f.borrow_mut() = silent();
        assert_eq!(op(&mut blk), Err(StorageError::Device));
        assert!(!blk.is_wedged() && blk.is_read_only());
        *f.borrow_mut() = Faults::default();
        let mut buf = [0u8; BLOCK_SIZE];
        blk.read_block(3, &mut buf).unwrap();
        // The reset took the request back: it does not land behind the reader.
        assert_eq!(buf, [7; BLOCK_SIZE]);
        let rung = notifies.get();
        for later in ops {
            assert_eq!(later(&mut blk), Err(StorageError::Device));
        }
        assert_eq!(
            notifies.get(),
            rung,
            "a read-only disk is asked for no write"
        );
    }
}

#[test]
fn recovery_is_tried_a_bounded_number_of_times() {
    let (blk, f, _n, _b) = recovering();
    let mut buf = [0u8; BLOCK_SIZE];
    *f.borrow_mut() = silent();
    for k in 0..=kernel_core::virtioblk::RECOVERY_LIMIT {
        assert_eq!(blk.read_block(0, &mut buf), Err(StorageError::Device));
        assert_eq!(
            blk.is_wedged(),
            k == kernel_core::virtioblk::RECOVERY_LIMIT,
            "wedge {k}"
        );
    }
    *f.borrow_mut() = Faults::default();
    assert_eq!(blk.read_block(0, &mut buf), Err(StorageError::Device));
}

#[test]
fn a_device_that_does_not_come_back_the_same_stays_wedged() {
    for broken in [
        Faults {
            stuck_reset: true,
            ..silent()
        },
        Faults {
            drop_flush: true,
            ..silent()
        },
    ] {
        let (blk, f, notifies, _b) = recovering();
        *f.borrow_mut() = broken;
        host_clock_step(1_000_000);
        let mut buf = [0u8; BLOCK_SIZE];
        assert_eq!(blk.read_block(0, &mut buf), Err(StorageError::Device));
        assert!(blk.is_wedged());
        let rung = notifies.get();
        assert_eq!(blk.read_block(0, &mut buf), Err(StorageError::Device));
        assert_eq!(notifies.get(), rung);
    }
}
