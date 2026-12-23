//! virtio-blk — the driver itself, defined ONCE, over any transport (REQ-DRV-001, ADR-036/ADR-037).
//!
//! The first real driver landed inside the aarch64 target crate (REQ-DRV-003). That was the right
//! shape for one target and the wrong shape for three: a split virtqueue, a feature handshake and a
//! request layout are **bus** facts, not CPU facts, so a per-target copy would mean the two
//! *first-class* targets (AMD64, RISC-V) either had no real storage or had a second implementation of
//! the same protocol — which is exactly the duplication gap-register Issue 1 exists to prevent.
//!
//! Two seams keep it one driver:
//!
//! * [`VirtioHal`] — what a **CPU backend** provides: a DMA-able identity-mapped frame (each target's
//!   own frame allocator) and a barrier instruction (`dsb sy` on aarch64, `fence iorw, iorw` on
//!   RISC-V, `mfence` on x86-64).
//! * [`Transport`] — how the **bus** exposes the device's registers. [`MmioTransport`] is virtio-mmio
//!   (modern/v2), used by both QEMU `virt` machines; x86-64's q35 has no MMIO window at all and speaks
//!   virtio-**pci**, whose registers live in capability-described BAR regions — so that target
//!   implements this trait instead of getting its own driver (ADR-037).
//!
//! Everything else — reset, negotiation, queue setup, descriptor chains, the bounded poll, the
//! `BlockDevice` impl — is this module, and is proved identically on every target that has a disk.
//!
//! **No ambient authority (ADR-023).** The driver holds only the frames it allocated for its ring and
//! data buffer; a block op is authorized by the same [`crate::spine::CapEngine`] when the device is
//! wrapped in a [`crate::device::DeviceGuard`] (REQ-DRV-002), which [`device_suite`] proves live.
//!
//! **Contract-honest failure.** `init` fails closed on a legacy (v1) transport, a device that does not
//! offer `VIRTIO_F_VERSION_1`, a rejected feature set, or a missing queue — a mis-negotiation is a
//! clean error, never a silently wrong-mode driver. `submit` polls with a bound, so a device that
//! never completes returns [`StorageError::Device`] instead of hanging past the VM watchdog.
//!
//! **Coherency note (honest).** QEMU's virtio DMA is coherent with the guest, so the ring/buffer
//! frames need no cache maintenance; the barrier orders our Normal-memory ring writes before the
//! Device-memory `QueueNotify`. Real hardware would additionally need clean/invalidate around the DMA
//! buffers — stated, not assumed away.
use core::marker::PhantomData;
use core::ptr::{read_volatile, write_volatile};

use crate::device::{DeviceError, DeviceGuard};
use crate::dma::DmaRegistry;
use crate::spine::{CapEngine, Constraints, Scope};
use crate::storage::{BlockDevice, Journal, StorageError, BLOCK_SIZE};

// virtio-mmio register offsets (VIRTIO 1.1 §4.2.2).
const R_MAGIC: usize = 0x000;
const R_VERSION: usize = 0x004;
const R_DEVICE_ID: usize = 0x008;
const R_DEVICE_FEATURES: usize = 0x010;
const R_DEVICE_FEATURES_SEL: usize = 0x014;
const R_DRIVER_FEATURES: usize = 0x020;
const R_DRIVER_FEATURES_SEL: usize = 0x024;
const R_QUEUE_SEL: usize = 0x030;
const R_QUEUE_NUM_MAX: usize = 0x034;
const R_QUEUE_NUM: usize = 0x038;
const R_QUEUE_READY: usize = 0x044;
const R_QUEUE_NOTIFY: usize = 0x050;
const R_INTERRUPT_STATUS: usize = 0x060;
const R_INTERRUPT_ACK: usize = 0x064;
const R_STATUS: usize = 0x070;
const R_QUEUE_DESC_LOW: usize = 0x080;
const R_QUEUE_DESC_HIGH: usize = 0x084;
const R_QUEUE_DRIVER_LOW: usize = 0x090; // avail ring
const R_QUEUE_DRIVER_HIGH: usize = 0x094;
const R_QUEUE_DEVICE_LOW: usize = 0x0a0; // used ring
const R_QUEUE_DEVICE_HIGH: usize = 0x0a4;
const R_CONFIG: usize = 0x100; // device-specific config; blk capacity (u64 sectors) at +0

const VIRTIO_MAGIC: u32 = 0x7472_6976; // "virt" (little-endian)
const VIRTIO_VERSION_MODERN: u32 = 2;
const VIRTIO_ID_BLOCK: u32 = 2;

// Device status bits.
const S_ACKNOWLEDGE: u32 = 1;
const S_DRIVER: u32 = 2;
const S_DRIVER_OK: u32 = 4;
const S_FEATURES_OK: u32 = 8;
const S_FAILED: u32 = 0x80;

// Feature bits (offset within their 32-bit half).
const F_BLK_FLUSH_BIT: u32 = 9; // VIRTIO_BLK_F_FLUSH, in the low half (bits 0..31)
const F_VERSION_1_BIT: u32 = 0; // VIRTIO_F_VERSION_1 == bit 32, i.e. bit 0 of the high half
/// VIRTIO_F_IOMMU_PLATFORM == bit 33, i.e. bit 1 of the high half. Offered only when the
/// platform sits behind an IOMMU; accepting it commits descriptors to IOVAs the platform
/// translates - which is exactly what the VT-d identity domain provides, so addresses do not
/// change. Declining it makes a device that REQUIRES the feature clear FEATURES_OK.
const F_IOMMU_PLATFORM_BIT: u32 = 1;

// Split-virtqueue descriptor flags.
const VIRTQ_DESC_F_NEXT: u16 = 1;
const VIRTQ_DESC_F_WRITE: u16 = 2; // buffer is device-writable (a READ into our memory)

// virtio-blk request types + status.
const VIRTIO_BLK_T_IN: u32 = 0; // read from device into memory
const VIRTIO_BLK_T_OUT: u32 = 1; // write from memory to device
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_S_OK: u8 = 0;

/// virtio-blk transfers in 512-byte sectors; our block is one page.
pub const SECTOR_SIZE: usize = 512;
/// Sectors per [`BLOCK_SIZE`] block.
pub const SECTORS_PER_BLOCK: u64 = (BLOCK_SIZE / SECTOR_SIZE) as u64;

/// Descriptor-table entry (VIRTIO 1.1 §2.6.5): 16 bytes, packed.
#[repr(C)]
#[derive(Clone, Copy)]
struct VirtqDesc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

/// Byte offsets within our single ring frame. Desc table, avail ring and used ring each get an
/// aligned, non-overlapping region (modern virtio allows split placement — that is what the three
/// QueueDesc/Driver/Device address registers are for). The request header and status byte reuse the
/// tail of the same frame, well clear of the rings at any queue size we pick.
const OFF_DESC: usize = 0; // desc table: N * 16 B (N <= 32 -> <= 512 B)
const OFF_AVAIL: usize = 512; // avail ring: 6 + 2N B
const OFF_USED: usize = 1024; // used ring: 6 + 8N B
const OFF_HDR: usize = 1536; // IN_FLIGHT 16-byte request headers
const OFF_STATUS: usize = 1792; // IN_FLIGHT 1-byte statuses

/// Queue size we request (capped by `QueueNumMax`): room for `IN_FLIGHT` requests of a header,
/// `RUN_BLOCKS` data descriptors and a status each (ADR-252).
const QSIZE_WANT: u16 = (IN_FLIGHT * (RUN_BLOCKS + 2)) as u16;
/// Blocks one request may move (ADR-248).
pub const RUN_BLOCKS: usize = 6;
/// Requests the driver keeps in flight at once, behind one doorbell (ADR-252).
pub const IN_FLIGHT: usize = 4;
/// Data frames beyond the first: one per block of every request in flight.
const RUN_EXTRA: usize = IN_FLIGHT * RUN_BLOCKS - 1;
/// DMA regions a live virtio-blk holds: the ring frame and one data frame per block in flight.
pub const DMA_REGIONS: usize = 1 + IN_FLIGHT * RUN_BLOCKS;

/// How a bus exposes one virtio device's registers. Implemented by [`MmioTransport`] here, and by a
/// target that must reach the device over a different bus (x86-64's virtio-pci, ADR-037).
///
/// Every method is `unsafe` because each one touches device registers: the implementor promises the
/// addresses it was built from are mapped, aligned, and belong to a virtio device of the right kind.
/// The driver calls them in the order VIRTIO 1.1 §3.1.1 requires and never concurrently.
pub trait Transport {
    /// `(transport version as this bus reports it, virtio device id)` — for the caller's boot log and
    /// for the device-kind check the constructor already made.
    fn identity(&self) -> (u32, u32);
    /// Read the 32-bit half `sel` (0 = bits 0..31, 1 = bits 32..63) of the device feature bits.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn device_features(&self, sel: u32) -> u32;
    /// Write the 32-bit half `sel` of the driver (accepted) feature bits.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn set_driver_features(&self, sel: u32, value: u32);
    /// Read the device status byte.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn status(&self) -> u32;
    /// Write the device status byte.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn set_status(&self, value: u32);
    /// Bind one queue's device notification to a transport-specific interrupt vector. Legacy or
    /// MMIO transports return false and retain their existing wake path; PCI transports may map
    /// the vector through MSI-X. The driver never treats a false result as proof of interrupts.
    ///
    /// # Safety
    /// The caller must ensure the transport registers are validly mapped and queue configuration
    /// follows the transport synchronization requirements.
    unsafe fn configure_queue_interrupt(&self, _queue: u16, _vector: u16) -> bool {
        false
    }
    /// Select the queue subsequent queue calls refer to.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn select_queue(&self, queue: u16);
    /// Hook called ONCE, right after the driver selects the queue it will use, for a transport whose
    /// notify address depends on a per-queue register it must read while that queue is selected
    /// (virtio-pci's `queue_notify_off`). Latching it here is what lets [`Transport::notify`] take
    /// `&self` and never disturb `queue_select` with a request in flight. Default: nothing to do.
    ///
    /// # Safety
    /// A queue must be selected, and the transport's registers mapped.
    unsafe fn after_queue_select(&mut self) {}
    /// Largest queue size the selected queue supports (0 = the queue does not exist).
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn queue_num_max(&self) -> u32;
    /// Set the negotiated size of the selected queue.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn set_queue_num(&self, size: u32);
    /// Publish the selected queue's three ring addresses (physical).
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn set_queue_addrs(&self, desc: u64, avail: u64, used: u64);
    /// Mark the selected queue live.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn queue_ready(&self);
    /// Tell the device a queue has new buffers.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn notify(&self, queue: u16);
    /// Read the transport's interrupt status. Bit 0 means one or more used buffers are ready;
    /// bit 1 means a device configuration change. A transport without a wired interrupt source
    /// returns zero rather than fabricating delivery.
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently.
    unsafe fn interrupt_status(&self) -> u32 {
        0
    }
    /// Acknowledge the transport interrupt bits that were observed. The value is a bit mask and
    /// is intentionally transport-local because virtio-mmio uses a dedicated ACK register while
    /// virtio-pci's legacy ISR is read-to-ack.
    ///
    /// # Safety
    /// The transport's interrupt register must be mapped and the caller must acknowledge only bits
    /// it has actually observed.
    unsafe fn ack_interrupt(&self, _bits: u32) {}
    /// Read 8 bytes of device-specific config space at `off` (blk capacity is at 0).
    ///
    /// # Safety
    /// The transport's registers must be mapped and the caller must not call these concurrently — the
    /// driver calls them in the order VIRTIO 1.1 §3.1.1 requires, with one request in flight.
    unsafe fn config_u64(&self, off: usize) -> u64;
}

/// The per-target CPU seam. Everything a virtio driver needs from a CPU backend, and nothing else.
pub trait VirtioHal {
    /// A zeroed 4 KiB frame the device may DMA to/from. MUST be identity-mapped (VA == PA), because
    /// the returned address is both what the driver writes through and what it hands the device.
    /// `None` means the frame allocator is exhausted — `init` then fails closed.
    fn alloc_frame() -> Option<usize>;
    /// Full system barrier: orders Normal-memory ring writes before the Device-memory notify, and the
    /// used-ring read after `used.idx` is observed to advance.
    fn barrier();
    /// A monotonic clock in nanoseconds. Bounds a completion wait in TIME (ADR-150): a spin count
    /// measures how fast this CPU polls, not how long the device has had, and a starved host made
    /// a healthy device look dead under a count that was generous on an idle one.
    fn now_ns() -> u64;
}

/// Where a target's virtio-mmio transports live.
#[derive(Clone, Copy, Debug)]
pub struct MmioLayout {
    /// Address of transport slot 0.
    pub base: usize,
    /// Bytes between slots.
    pub stride: usize,
    /// Number of slots to scan.
    pub slots: usize,
}

/// What `init` observed, so the CALLER prints it with its own console. Returning the facts instead of
/// logging them is what lets one driver serve targets whose `kprintln!` are different macros.
#[derive(Clone, Copy, Debug)]
pub struct InitReport {
    pub version: u32,
    pub device_id: u32,
    pub features_lo: u32,
    pub features_hi: u32,
    pub flush_ok: bool,
    pub queue_num_max: u32,
    pub qsize: u16,
    pub capacity_sectors: u64,
}

#[inline]
unsafe fn r32(base: usize, off: usize) -> u32 {
    // SAFETY: caller passes a mapped virtio-mmio register address (device memory, 4-byte aligned).
    read_volatile((base + off) as *const u32)
}

#[inline]
unsafe fn w32(base: usize, off: usize, v: u32) {
    // SAFETY: as above; virtio-mmio registers are 32-bit and 4-byte aligned.
    write_volatile((base + off) as *mut u32, v);
}

#[inline]
unsafe fn r64_config(base: usize, off: usize) -> u64 {
    let lo = r32(base, R_CONFIG + off) as u64;
    let hi = r32(base, R_CONFIG + off + 4) as u64;
    (hi << 32) | lo
}

/// Scan `layout`'s slots for a block transport. Returns its MMIO base, or `None` when none is attached
/// (bare `cargo run` with no `-drive`) — the graceful-skip path every target shares.
///
/// # Safety
/// Every address in `layout` must be mapped as device memory in the active address space.
pub unsafe fn probe(layout: &MmioLayout) -> Option<usize> {
    probe_nth(layout, 0)
}

/// Scan for the `nth` (0-based) block transport in `layout`. A target that attaches more than one disk
/// — a scratch medium for the destructive suites and a PERSISTENT one the OS keeps its store on
/// (REQ-STOR-003) — needs to address them separately, and by index is the only ordering the transport
/// window gives. Returns `None` when there are fewer than `nth + 1` block devices.
///
/// # Safety
/// Every address in `layout` must be mapped as device memory in the active address space.
pub unsafe fn probe_nth(layout: &MmioLayout, nth: usize) -> Option<usize> {
    probe_nth_kind(layout, VIRTIO_ID_BLOCK, nth)
}

/// Scan for the `nth` (0-based) transport of a given virtio DEVICE KIND — block (2), network (1), … A
/// second device kind is a second `device_id`, not a second driver framework (ADR-041).
///
/// # Safety
/// Every address in `layout` must be mapped as device memory in the active address space.
pub unsafe fn probe_nth_kind(layout: &MmioLayout, device_id: u32, nth: usize) -> Option<usize> {
    let mut seen = 0usize;
    for i in 0..layout.slots {
        let base = layout.base + i * layout.stride;
        if r32(base, R_MAGIC) != VIRTIO_MAGIC {
            continue;
        }
        // DeviceID 0 == a present-but-empty transport slot; keep scanning for the kind asked for.
        if r32(base, R_DEVICE_ID) == device_id {
            if seen == nth {
                return Some(base);
            }
            seen += 1;
        }
    }
    None
}

/// The virtio-mmio (modern / v2) transport: one register window, the layout VIRTIO 1.1 §4.2.2 fixes.
pub struct MmioTransport {
    base: usize,
    version: u32,
    device_id: u32,
}

impl MmioTransport {
    /// Bind to the transport at `base`, refusing anything that is not a modern virtio **block**
    /// device: a wrong magic, a legacy (v1) transport, or another device kind. Failing here is why the
    /// driver body never has to re-check what it is talking to.
    ///
    /// # Safety
    /// `base` must be mapped as device memory (typically a base returned by [`probe`]).
    pub unsafe fn new(base: usize) -> Result<Self, &'static str> {
        Self::new_for(base, VIRTIO_ID_BLOCK)
    }

    /// Bind to the transport at `base`, requiring the given virtio device KIND — block (2), network (1), …
    /// Checking the kind here is why no driver body has to re-check what it is talking to.
    ///
    /// # Safety
    /// `base` must be mapped as device memory (typically from [`probe_nth_kind`]).
    pub unsafe fn new_for(base: usize, want_device_id: u32) -> Result<Self, &'static str> {
        if r32(base, R_MAGIC) != VIRTIO_MAGIC {
            return Err("no virtio magic at this transport address");
        }
        let version = r32(base, R_VERSION);
        let device_id = r32(base, R_DEVICE_ID);
        if version != VIRTIO_VERSION_MODERN {
            return Err("legacy (v1) virtio-mmio not supported — fail closed");
        }
        if device_id != want_device_id {
            return Err("transport is not the requested device kind — fail closed");
        }
        Ok(MmioTransport {
            base,
            version,
            device_id,
        })
    }
}

impl Transport for MmioTransport {
    fn identity(&self) -> (u32, u32) {
        (self.version, self.device_id)
    }
    unsafe fn device_features(&self, sel: u32) -> u32 {
        w32(self.base, R_DEVICE_FEATURES_SEL, sel);
        r32(self.base, R_DEVICE_FEATURES)
    }
    unsafe fn set_driver_features(&self, sel: u32, value: u32) {
        w32(self.base, R_DRIVER_FEATURES_SEL, sel);
        w32(self.base, R_DRIVER_FEATURES, value);
    }
    unsafe fn status(&self) -> u32 {
        r32(self.base, R_STATUS)
    }
    unsafe fn set_status(&self, value: u32) {
        w32(self.base, R_STATUS, value);
    }
    unsafe fn select_queue(&self, queue: u16) {
        w32(self.base, R_QUEUE_SEL, queue as u32);
    }
    unsafe fn queue_num_max(&self) -> u32 {
        r32(self.base, R_QUEUE_NUM_MAX)
    }
    unsafe fn set_queue_num(&self, size: u32) {
        w32(self.base, R_QUEUE_NUM, size);
    }
    unsafe fn set_queue_addrs(&self, desc: u64, avail: u64, used: u64) {
        w32(self.base, R_QUEUE_DESC_LOW, desc as u32);
        w32(self.base, R_QUEUE_DESC_HIGH, (desc >> 32) as u32);
        w32(self.base, R_QUEUE_DRIVER_LOW, avail as u32);
        w32(self.base, R_QUEUE_DRIVER_HIGH, (avail >> 32) as u32);
        w32(self.base, R_QUEUE_DEVICE_LOW, used as u32);
        w32(self.base, R_QUEUE_DEVICE_HIGH, (used >> 32) as u32);
    }
    unsafe fn queue_ready(&self) {
        w32(self.base, R_QUEUE_READY, 1);
    }
    unsafe fn notify(&self, queue: u16) {
        w32(self.base, R_QUEUE_NOTIFY, queue as u32);
    }
    unsafe fn interrupt_status(&self) -> u32 {
        r32(self.base, R_INTERRUPT_STATUS)
    }
    unsafe fn ack_interrupt(&self, bits: u32) {
        w32(self.base, R_INTERRUPT_ACK, bits);
    }
    unsafe fn config_u64(&self, off: usize) -> u64 {
        r64_config(self.base, off)
    }
}

/// The config-space write, for the one driver that needs it (virtio-input's select/subsel
/// pair, ADR-080). virtio-mmio config bytes live in one 32-bit-wide register window, so the
/// byte write is a read-modify-write of the ALIGNED word containing it: the neighboring
/// bytes are written back exactly as they were read, and the select field's idempotence
/// makes the two-write select/subsel sequence safe.
impl crate::vinput::ConfigWrite for MmioTransport {
    unsafe fn set_config_u32(&mut self, off: usize, value: u32) {
        // SAFETY: `base + R_CONFIG` is the mapped config window (the same window
        // `config_u64` reads); virtio-mmio config accesses are 32-bit wide by spec.
        w32(self.base, R_CONFIG + off, value);
    }
}

/// A live virtio-blk device: its transport, the identity-mapped addresses of its single virtqueue's
/// rings and request buffers (the DMA targets handed to the device), its capacity, and whether FLUSH
/// was negotiated.
pub struct VirtioBlk<H: VirtioHal, T: Transport> {
    transport: T,
    desc: usize,
    avail: usize,
    used: usize,
    hdr: usize,
    status: usize,
    data: usize,
    /// The further data frames a run read fills after `data` (ADR-248).
    run: [usize; RUN_EXTRA],
    qsize: u16,
    capacity_sectors: u64,
    flush_ok: bool,
    /// What this device may be told about (REQ-DRV-006, ADR-043). `virtioblk` predates `virtq` and keeps its
    /// own fixed ring, so it carries its own registry — otherwise its descriptors would be the one path in
    /// the kernel that still names addresses nobody registered.
    dma: DmaRegistry,
    /// Completion-wait budget for [`Self::submit`], in nanoseconds of [`VirtioHal::now_ns`].
    /// Defaults to [`SUBMIT_BUDGET_NS`]; a caller driving PROBE kicks (the VT-d suite pays one
    /// timeout per kick when the platform loses completions) may tighten it without touching every
    /// other user.
    completion_budget_ns: u64,
    /// How a submission waits for its completions (ADR-260): `None` spins, as every boot suite and
    /// the fuzz sweep do; `Some(wait)` hands each look to the platform, which sleeps until an
    /// interrupt unless `ready` already holds. The clock bound applies either way.
    wait: Option<CompletionWait>,
    /// Batches completed while sleeping on the platform's wait, and while spinning.
    slept: core::cell::Cell<u64>,
    polled: core::cell::Cell<u64>,
    /// A posted batch failed after the doorbell: the device may still own its buffers and answer
    /// it late, where the next request would take that answer (or that DMA) for its own. Every
    /// request refuses until [`reset`](Self::reset) brings both sides' rings back to zero.
    wedged: core::cell::Cell<bool>,
    /// Reset the device as soon as a request is left with it (ADR-319). Off until the owner asks:
    /// the boot suites wedge the scratch disk on purpose and read the faults it leaves.
    recovery: bool,
    /// Automatic resets spent, of [`RECOVERY_LIMIT`].
    recoveries: core::cell::Cell<u32>,
    /// A write or flush was left with the device and the device was recovered: what it put on the
    /// medium is unknown, so nothing may be written over it before the journal has replayed.
    read_only: core::cell::Cell<bool>,
    /// The MSI-X entry the queue was bound to: a device reset forgets it.
    irq_entry: Option<u16>,
    _hal: PhantomData<H>,
}

/// A platform's completion wait: return when `ready()` holds or an interrupt arrived. It must not
/// sleep when `ready()` already holds, and it must wake within the completion budget even if the
/// device never answers (a timer), or a dead device would stop the machine.
pub type CompletionWait = fn(ready: &dyn Fn() -> bool);

/// The default bounded wait for one request completion: twenty seconds of the platform's clock.
/// A healthy device finishes in microseconds and a starved emulator in well under a second, so
/// only a device that will never answer exhausts it - and the bound is on the DEVICE's time, not
/// on how many times this CPU managed to look (ADR-150: on a loaded CI runner an iteration count
/// that was generous on an idle machine declared a healthy disk dead, twice).
pub const SUBMIT_BUDGET_NS: u64 = 20_000_000_000;

/// Automatic resets one boot may spend on a disk that keeps requests (ADR-319). Each costs the
/// request's whole completion budget first; past this the disk stays wedged until reboot.
pub const RECOVERY_LIMIT: u32 = 3;
/// How long a device may take to read back status 0 after a reset (VIRTIO 1.1 §4.1.4.3.2).
const RESET_BUDGET_NS: u64 = 1_000_000_000;

impl<H: VirtioHal, T: Transport> VirtioBlk<H, T> {
    /// Bring the device up: reset → feature negotiation → queue 0 setup → DRIVER_OK. Returns the
    /// device plus an [`InitReport`] for the caller to log. Fails closed on anything unexpected.
    ///
    /// # Safety
    /// `transport` must be bound to a live virtio block device, and `H::alloc_frame` must return
    /// identity-mapped frames the caller owns exclusively.
    pub unsafe fn init(mut transport: T) -> Result<(Self, InitReport), &'static str> {
        let (version, device_id) = transport.identity();

        // 1 — reset, then ACKNOWLEDGE + DRIVER (VIRTIO 1.1 §3.1.1).
        transport.set_status(0);
        let mut status = S_ACKNOWLEDGE;
        transport.set_status(status);
        status |= S_DRIVER;
        transport.set_status(status);

        // 2 — feature negotiation. Accept only VIRTIO_F_VERSION_1 (mandatory for modern) plus
        //     VIRTIO_BLK_F_FLUSH when offered (a real durability barrier). Everything else is cleared:
        //     we implement nothing that needs it.
        let features_lo = transport.device_features(0);
        let features_hi = transport.device_features(1);

        let version1 = (features_hi & (1 << F_VERSION_1_BIT)) != 0;
        let flush_ok = (features_lo & (1 << F_BLK_FLUSH_BIT)) != 0;
        // Acknowledge the platform-IOMMU feature whenever offered: behind the VT-d identity
        // domain descriptor addresses are unchanged, so acceptance costs nothing and a device
        // that REQUIRES the feature keeps FEATURES_OK.
        let iommu_platform = (features_hi & (1 << F_IOMMU_PLATFORM_BIT)) != 0;
        if !version1 {
            return Err("device does not offer VIRTIO_F_VERSION_1 — fail closed");
        }
        let drv_lo = if flush_ok { 1 << F_BLK_FLUSH_BIT } else { 0 };
        let drv_hi = 1 << F_VERSION_1_BIT
            | if iommu_platform {
                1 << F_IOMMU_PLATFORM_BIT
            } else {
                0
            };
        transport.set_driver_features(0, drv_lo);
        transport.set_driver_features(1, drv_hi);

        // 3 — FEATURES_OK, then read it back: if the device clears it, our set is unacceptable.
        status |= S_FEATURES_OK;
        transport.set_status(status);
        if transport.status() & S_FEATURES_OK == 0 {
            transport.set_status(status | S_FAILED);
            return Err("device rejected negotiated features (FEATURES_OK cleared)");
        }

        // 4 — queue 0 setup: one frame for the rings + request buffers, one for the 4 KiB data buffer.
        transport.select_queue(0);
        transport.after_queue_select();
        let queue_num_max = transport.queue_num_max();
        if queue_num_max == 0 {
            return Err("queue 0 unavailable (QueueNumMax == 0)");
        }
        let qsize = core::cmp::min(QSIZE_WANT as u32, queue_num_max) as u16;

        let ring = H::alloc_frame().ok_or("frame allocator exhausted (ring)")?;
        let data = H::alloc_frame().ok_or("frame allocator exhausted (data)")?;

        let desc = ring + OFF_DESC;
        let avail = ring + OFF_AVAIL;
        let used = ring + OFF_USED;
        let hdr = ring + OFF_HDR;
        let status_buf = ring + OFF_STATUS;

        transport.set_queue_num(qsize as u32);
        transport.set_queue_addrs(desc as u64, avail as u64, used as u64);
        H::barrier();
        transport.queue_ready();

        // 5 — DRIVER_OK: the device is live.
        status |= S_DRIVER_OK;
        transport.set_status(status);

        let capacity_sectors = transport.config_u64(0);

        // Register the two frames this driver hands the device: the ring (descriptors + both rings + the
        // request header and status byte) and the 4 KiB data buffer.
        let mut dma = DmaRegistry::new();
        dma.register(ring, crate::dma::PAGE, "virtio-blk.ring")
            .map_err(|_| "virtio-blk: the ring frame was refused as a DMA region")?;
        dma.register(data, crate::dma::PAGE, "virtio-blk.data")
            .map_err(|_| "virtio-blk: the data frame was refused as a DMA region")?;
        let mut run = [0usize; RUN_EXTRA];
        for f in run.iter_mut() {
            *f = H::alloc_frame().ok_or("frame allocator exhausted (run data)")?;
            dma.register(*f, crate::dma::PAGE, "virtio-blk.run")
                .map_err(|_| "virtio-blk: a run data frame was refused as a DMA region")?;
        }

        Ok((
            VirtioBlk {
                transport,
                desc,
                avail,
                used,
                hdr,
                status: status_buf,
                data,
                run,
                qsize,
                capacity_sectors,
                flush_ok,
                dma,
                completion_budget_ns: SUBMIT_BUDGET_NS,
                wait: None,
                slept: core::cell::Cell::new(0),
                polled: core::cell::Cell::new(0),
                wedged: core::cell::Cell::new(false),
                recovery: false,
                recoveries: core::cell::Cell::new(0),
                read_only: core::cell::Cell::new(false),
                irq_entry: None,
                _hal: PhantomData,
            },
            InitReport {
                version,
                device_id,
                features_lo,
                features_hi,
                flush_ok,
                queue_num_max,
                qsize,
                capacity_sectors,
            },
        ))
    }

    /// Tighten (or restore) the completion-wait budget for SUBSEQUENT requests, in nanoseconds.
    /// Probe callers - the VT-d suite pays one full timeout per kick when the platform loses
    /// completions - set a smaller bound here instead of paying the default twenty seconds per
    /// stimulus.
    pub fn set_completion_budget_ns(&mut self, budget_ns: u64) {
        self.completion_budget_ns = budget_ns;
    }

    /// Wait for completions through `wait` (sleeping until an interrupt) instead of spinning, or
    /// spin again with `None` (ADR-260).
    pub fn set_completion_wait(&mut self, wait: Option<CompletionWait>) {
        self.wait = wait;
    }

    /// Point the request queue's interrupt at MSI-X table entry `entry`, the device reading the
    /// binding back (a refusal reads as the 0xFFFF sentinel and returns false). A transport with
    /// no such binding (virtio-mmio's single interrupt line) returns false.
    pub fn bind_queue_interrupt(&mut self, entry: u16) -> bool {
        // SAFETY: the transport's registers are mapped; queue 0 is the only queue and no request
        // is in flight while the caller rebinds it.
        let bound = unsafe { self.transport.configure_queue_interrupt(0, entry) };
        self.irq_entry = bound.then_some(entry);
        bound
    }

    /// From here on, a request left with the device resets it at once (ADR-319).
    pub fn enable_recovery(&mut self) {
        self.recovery = true;
    }

    /// Did an automatic recovery fence this disk against writes? (ADR-319)
    pub fn is_read_only(&self) -> bool {
        self.read_only.get()
    }

    /// A request stayed with the device. The failing call still returns its error; with recovery on,
    /// the device is reset BEFORE it does, so nothing of that request can land afterwards.
    fn wedge(&self, mutating: bool) {
        self.wedged.set(true);
        if self.recovery && self.recoveries.get() < RECOVERY_LIMIT {
            self.recoveries.set(self.recoveries.get() + 1);
            self.read_only.set(self.read_only.get() || mutating);
            // A reset that fails leaves the driver wedged, which is the answer already.
            let _ = self.rebuild();
        }
    }

    /// Batches completed while sleeping on the platform's wait, and while spinning.
    pub fn completion_counts(&self) -> (u64, u64) {
        (self.slept.get(), self.polled.get())
    }

    /// The completion-wait budget in force, in nanoseconds.
    pub fn completion_budget_ns(&self) -> u64 {
        self.completion_budget_ns
    }

    /// The LIVE grants this driver holds for ITS device, named by owner (ring, data). The VT-d
    /// suite consumes exactly these to program this device's per-device window domain (ADR-075):
    /// the registry decides, the tables obey.
    pub fn dma_grants(&self) -> alloc::vec::Vec<crate::dma::Grant> {
        self.dma.grants()
    }

    /// Recover a device after an error: full reset → renegotiate → re-publish the SAME rings and
    /// buffers (the frames are still ours) → DRIVER_OK. The queue's avail/used indices restart at
    /// zero on both sides, which is exactly what a fresh init produces, so no request can be
    /// half-answered afterwards. Idempotent: resetting a healthy device is harmless.
    pub fn reset(&mut self) -> Result<(), &'static str> {
        self.rebuild()?;
        // SAFETY: queue 0 is still selected.
        unsafe { self.transport.after_queue_select() };
        Ok(())
    }

    /// [`Self::reset`] without `&mut`, for a read that must recover (ADR-319). It does not latch the
    /// queue's notify address again: that is a property of queue 0, which no reset moves.
    fn rebuild(&self) -> Result<(), &'static str> {
        // Wedged until DRIVER_OK: a reset that fails half way must not look healthy.
        self.wedged.set(true);
        unsafe {
            self.transport.set_status(0);
            let started = H::now_ns();
            while self.transport.status() != 0 {
                if H::now_ns().wrapping_sub(started) > RESET_BUDGET_NS {
                    return Err("reset: the device never read back as reset");
                }
                core::hint::spin_loop();
            }
            let mut status = S_ACKNOWLEDGE;
            self.transport.set_status(status);
            status |= S_DRIVER;
            self.transport.set_status(status);

            let features_lo = self.transport.device_features(0);
            let features_hi = self.transport.device_features(1);
            let version1 = (features_hi & (1 << F_VERSION_1_BIT)) != 0;
            if !version1 {
                return Err("reset: device no longer offers VIRTIO_F_VERSION_1 — fail closed");
            }
            // A disk that comes back without FLUSH, or another size, is not the one mounted.
            if (features_lo & (1 << F_BLK_FLUSH_BIT) != 0) != self.flush_ok
                || self.transport.config_u64(0) != self.capacity_sectors
            {
                return Err("reset: the device's features or capacity changed — fail closed");
            }
            let iommu_platform = (features_hi & (1 << F_IOMMU_PLATFORM_BIT)) != 0;
            let drv_lo = if self.flush_ok {
                1 << F_BLK_FLUSH_BIT
            } else {
                0
            };
            let drv_hi = 1 << F_VERSION_1_BIT
                | if iommu_platform {
                    1 << F_IOMMU_PLATFORM_BIT
                } else {
                    0
                };
            self.transport.set_driver_features(0, drv_lo);
            self.transport.set_driver_features(1, drv_hi);

            status |= S_FEATURES_OK;
            self.transport.set_status(status);
            if self.transport.status() & S_FEATURES_OK == 0 {
                self.transport.set_status(status | S_FAILED);
                return Err("reset: device rejected negotiated features (FEATURES_OK cleared)");
            }

            self.transport.select_queue(0);
            if self.transport.queue_num_max() < self.qsize as u32 {
                return Err("reset: queue 0 unavailable or shrunk");
            }
            if let Some(entry) = self.irq_entry {
                if !self.transport.configure_queue_interrupt(0, entry) {
                    return Err("reset: the queue's interrupt vector was not taken back");
                }
            }
            self.transport.set_queue_num(self.qsize as u32);
            // The indices live in OUR memory: a device reset restarts its own count at zero, so
            // ours must too, or it would replay every chain posted before the reset.
            core::ptr::write_volatile((self.avail + 2) as *mut u16, 0);
            core::ptr::write_volatile((self.used + 2) as *mut u16, 0);
            self.transport
                .set_queue_addrs(self.desc as u64, self.avail as u64, self.used as u64);
            H::barrier();
            self.transport.queue_ready();

            status |= S_DRIVER_OK;
            self.transport.set_status(status);
        }
        self.wedged.set(false);
        Ok(())
    }

    /// Did a request stay with the device? Every request is refused while it holds.
    pub fn is_wedged(&self) -> bool {
        self.wedged.get()
    }

    /// Would an address this driver never registered be refused as a descriptor? The suite asks this to
    /// prove the DMA gate denies by default (REQ-DRV-006, ADR-043) rather than merely existing.
    pub fn dma_gate_refuses_unregistered(&self) -> bool {
        // An address far from either registered frame, and one that overruns the data frame.
        !self.dma.visible(0x7fff_0000_0000, 64)
            && !self.dma.visible(self.data, crate::dma::PAGE * 2)
    }

    /// DMA regions this driver registered (its ring and data frames).
    pub fn dma_regions(&self) -> usize {
        self.dma.live_regions()
    }

    /// Raw device capacity in 512-byte sectors (geometry, as the device reported it).
    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// Write descriptor `i` in the table.
    #[inline]
    unsafe fn set_desc(&self, i: usize, addr: u64, len: u32, flags: u16, next: u16) {
        // SAFETY: `i` < qsize; the desc table is our identity-mapped ring frame.
        let d = (self.desc + i * core::mem::size_of::<VirtqDesc>()) as *mut VirtqDesc;
        write_volatile(
            d,
            VirtqDesc {
                addr,
                len,
                flags,
                next,
            },
        );
    }

    /// Post every head in `reqs` to the avail ring, ring the doorbell ONCE, and poll the used ring
    /// until each has completed (ADR-252; one entry is the single-request case). Each request is
    /// `(head, bytes the device must report writing, its status byte's address)`. The poll is
    /// BOUNDED IN TIME across the whole batch: a device that has not answered within the budget
    /// returns `Err` rather than spinning forever (the VM watchdog is only the backstop), and a
    /// device that answers late but within it is a slow device, not a dead one. Completions may
    /// arrive in any order, but every used-ring entry is VALIDATED before it counts: its `id` must
    /// name a head of THIS batch not already answered (a device naming another descriptor, or the
    /// same one twice, is lying about whose request finished), its byte count must be exactly that
    /// request's, and its status byte must be OK.
    unsafe fn submit_batch(
        &self,
        reqs: &[(u16, u32, usize)],
        mutating: bool,
    ) -> Result<(), StorageError> {
        if reqs.is_empty() || reqs.len() > IN_FLIGHT || self.wedged.get() {
            return Err(StorageError::Device);
        }
        // avail ring layout: [flags:u16][idx:u16][ring:u16 * qsize][used_event:u16]
        let avail_idx_ptr = (self.avail + 2) as *mut u16;
        let avail_ring = (self.avail + 4) as *mut u16;
        // used ring layout:  [flags:u16][idx:u16][ring:{id:u32,len:u32} * qsize]
        let used_idx_ptr = (self.used + 2) as *const u16;

        let cur = read_volatile(avail_idx_ptr);
        let mut seen = read_volatile(used_idx_ptr);
        for (i, &(head, _, _)) in reqs.iter().enumerate() {
            let slot = cur.wrapping_add(i as u16) % self.qsize;
            write_volatile(avail_ring.add(slot as usize), head);
        }
        H::barrier(); // ring writes visible before we bump idx
        write_volatile(avail_idx_ptr, cur.wrapping_add(reqs.len() as u16));
        H::barrier(); // idx visible before we notify

        self.transport.notify(0);

        // The bound is on the clock, not on a count: how many times the CPU can look in a second
        // depends on the emulator and the host's load, and neither says anything about the device.
        let started = H::now_ns();
        let mut answered = [false; IN_FLIGHT];
        let mut failed = false;
        for _ in 0..reqs.len() {
            while read_volatile(used_idx_ptr) == seen {
                if H::now_ns().wrapping_sub(started) > self.completion_budget_ns {
                    self.wedge(mutating);
                    return Err(StorageError::Device);
                }
                match self.wait {
                    // SAFETY (closure): the used index lies in this driver's ring frame.
                    Some(wait) => wait(&|| unsafe { read_volatile(used_idx_ptr) } != seen),
                    None => core::hint::spin_loop(),
                }
            }
            H::barrier(); // used.idx observed before we read the entry the device wrote

            // The completed entry lives at (seen % qsize): [id: u32][len: u32].
            let entry = (self.used + 4 + 8 * (seen % self.qsize) as usize) as *const u32;
            let id = read_volatile(entry);
            let len = read_volatile(entry.add(1));
            seen = seen.wrapping_add(1);
            let Some(i) = (0..reqs.len()).find(|&i| reqs[i].0 as u32 == id && !answered[i]) else {
                self.wedge(mutating);
                return Err(StorageError::Device);
            };
            answered[i] = true;
            if len != reqs[i].1 || read_volatile(reqs[i].2 as *const u8) != VIRTIO_BLK_S_OK {
                // Answered, so nothing of it is left in flight; the rest of the batch still is,
                // and is drained before the error is reported.
                failed = true;
            }
        }
        if failed {
            return Err(StorageError::Device);
        }
        let counter = if self.wait.is_some() {
            &self.slept
        } else {
            &self.polled
        };
        counter.set(counter.get() + 1);
        Ok(())
    }

    /// Issue one virtio-blk request. `has_data` builds the 3-descriptor chain (header, data, status);
    /// a flush omits the data descriptor. `device_writes_data` marks the data buffer device-writable
    /// (a READ). The completion is validated in FULL before success is reported: status must be OK
    /// AND the used-ring byte count must be EXACTLY what the chain promised — a device that completes
    /// short (a PARTIAL read or write) or long is an error, never silently-truncated data.
    unsafe fn request(
        &self,
        rtype: u32,
        sector: u64,
        has_data: bool,
        device_writes_data: bool,
    ) -> Result<(), StorageError> {
        // THE GATE (REQ-DRV-006, ADR-043): every address about to become a descriptor must be one this
        // driver registered. The header, status byte and data buffer all live in the two registered frames,
        // so a miscalculation that walked outside them is refused here instead of reaching the device.
        for (addr, len) in [
            (self.hdr, 16usize),
            (self.status, 1),
            (self.data, if has_data { BLOCK_SIZE } else { 0 }),
        ] {
            if len > 0 && !self.dma.visible(addr, len) {
                return Err(StorageError::Device);
            }
        }
        // Header: [type:le32][reserved:le32][sector:le64].
        let h = self.hdr as *mut u32;
        write_volatile(h.add(0), rtype);
        write_volatile(h.add(1), 0);
        write_volatile((self.hdr + 8) as *mut u64, sector);
        // Sentinel, so a device that writes nothing is detected as a failure, not a stale OK.
        write_volatile(self.status as *mut u8, 0xff);

        if has_data {
            self.set_desc(0, self.hdr as u64, 16, VIRTQ_DESC_F_NEXT, 1);
            let data_flags = VIRTQ_DESC_F_NEXT
                | if device_writes_data {
                    VIRTQ_DESC_F_WRITE
                } else {
                    0
                };
            self.set_desc(1, self.data as u64, BLOCK_SIZE as u32, data_flags, 2);
            self.set_desc(2, self.status as u64, 1, VIRTQ_DESC_F_WRITE, 0);
        } else {
            self.set_desc(0, self.hdr as u64, 16, VIRTQ_DESC_F_NEXT, 1);
            self.set_desc(1, self.status as u64, 1, VIRTQ_DESC_F_WRITE, 0);
        }

        // Bytes the DEVICE reports writing: the status byte always, plus the whole data buffer for
        // a READ. Anything else — a short READ (partial data), a padded WRITE, a padded FLUSH — is a
        // refused completion, checked BEFORE any data reaches the caller.
        let expect_wlen: u32 = if has_data && device_writes_data {
            BLOCK_SIZE as u32 + 1
        } else {
            1
        };
        self.submit_batch(&[(0, expect_wlen, self.status)], rtype != VIRTIO_BLK_T_IN)
    }

    /// The data frame for block `k` of a run.
    fn run_frame(&self, k: usize) -> usize {
        if k == 0 {
            self.data
        } else {
            self.run[k - 1]
        }
    }

    /// Blocks one request may carry on this queue: the data frames, and no more than the ring holds
    /// besides the header and status descriptors.
    pub fn run_blocks(&self) -> usize {
        RUN_BLOCKS
            .min((self.qsize as usize).saturating_sub(2))
            .max(1)
    }

    /// Requests this queue can hold at once, each a header, `run_blocks` data descriptors and a
    /// status (ADR-252). A device offering a small queue gets one in flight, as before.
    pub fn in_flight(&self) -> usize {
        (self.qsize as usize / (self.run_blocks() + 2)).clamp(1, IN_FLIGHT)
    }

    /// Post (without ringing the doorbell) request slot `j`: a READ, or with `write` a WRITE
    /// (ADR-318), of `m` consecutive blocks (1 <= m <= `run_blocks`) at `sector` through slot `j`'s
    /// data frames, as the chain header, `m` data descriptors (device-writable for a READ only),
    /// status, starting at descriptor `j * (RUN_BLOCKS + 2)`.
    /// Every address is gated first. Returns what [`Self::submit_batch`] validates the completion
    /// against: the head, the exact byte count (the status byte, plus `m` blocks for a READ), and
    /// the status byte's address.
    unsafe fn post_run(
        &self,
        j: usize,
        sector: u64,
        m: usize,
        write: bool,
    ) -> Result<(u16, u32, usize), StorageError> {
        if j >= self.in_flight() || m == 0 || m > self.run_blocks() {
            return Err(StorageError::Device);
        }
        let hdr = self.hdr + 16 * j;
        let status = self.status + j;
        if !self.dma.visible(hdr, 16) || !self.dma.visible(status, 1) {
            return Err(StorageError::Device);
        }
        for k in 0..m {
            if !self
                .dma
                .visible(self.run_frame(j * RUN_BLOCKS + k), BLOCK_SIZE)
            {
                return Err(StorageError::Device);
            }
        }
        let h = hdr as *mut u32;
        write_volatile(
            h.add(0),
            if write {
                VIRTIO_BLK_T_OUT
            } else {
                VIRTIO_BLK_T_IN
            },
        );
        write_volatile(h.add(1), 0);
        write_volatile((hdr + 8) as *mut u64, sector);
        write_volatile(status as *mut u8, 0xff);
        let d0 = j * (RUN_BLOCKS + 2);
        self.set_desc(d0, hdr as u64, 16, VIRTQ_DESC_F_NEXT, (d0 + 1) as u16);
        for k in 0..m {
            let d = d0 + k + 1;
            self.set_desc(
                d,
                self.run_frame(j * RUN_BLOCKS + k) as u64,
                BLOCK_SIZE as u32,
                VIRTQ_DESC_F_NEXT | if write { 0 } else { VIRTQ_DESC_F_WRITE },
                (d + 1) as u16,
            );
        }
        self.set_desc(d0 + m + 1, status as u64, 1, VIRTQ_DESC_F_WRITE, 0);
        let written = if write { 1 } else { m * BLOCK_SIZE + 1 };
        Ok((d0 as u16, written as u32, status))
    }

    /// Read `out` from block `start` in runs of `run_blocks`, `depth` requests behind each doorbell
    /// (ADR-252). A batch's bytes reach `out` only once EVERY request in it has validated, so a
    /// refused batch leaves its part of `out` untouched.
    fn read_runs(&self, start: usize, out: &mut [u8], depth: usize) -> Result<(), StorageError> {
        if !out.len().is_multiple_of(BLOCK_SIZE) {
            return Err(StorageError::BadBlockSize);
        }
        let n = out.len() / BLOCK_SIZE;
        if start + n > self.num_blocks() {
            return Err(StorageError::OutOfRange);
        }
        let per = self.run_blocks();
        let depth = depth.clamp(1, self.in_flight());
        for (c, batch) in out.chunks_mut(depth * per * BLOCK_SIZE).enumerate() {
            let first = start + c * depth * per;
            let mut reqs = [(0u16, 0u32, 0usize); IN_FLIGHT];
            let runs = batch.len().div_ceil(per * BLOCK_SIZE);
            // SAFETY: requests are only in flight inside this call; each slot's header, status and
            // data frames are ours and identity-mapped, and no two slots share a descriptor.
            unsafe {
                for (j, run) in batch.chunks(per * BLOCK_SIZE).enumerate() {
                    let sector = (first + j * per) as u64 * SECTORS_PER_BLOCK;
                    reqs[j] = self.post_run(j, sector, run.len() / BLOCK_SIZE, false)?;
                }
                self.submit_batch(&reqs[..runs], false)?;
                for (b, blk) in batch.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
                    let src = core::slice::from_raw_parts(
                        self.run_frame((b / per) * RUN_BLOCKS + b % per) as *const u8,
                        BLOCK_SIZE,
                    );
                    blk.copy_from_slice(src);
                }
            }
        }
        Ok(())
    }

    /// Write `blocks` from block `start` in runs of `run_blocks`, `depth` requests behind each
    /// doorbell (ADR-318). No order inside the run (ADR-296). The bytes are in the driver's frames
    /// before the doorbell, a batch is answered whole before the next is posted, and a failed batch
    /// posts nothing further.
    fn write_runs(
        &self,
        start: usize,
        blocks: &[&[u8; BLOCK_SIZE]],
        depth: usize,
    ) -> Result<(), StorageError> {
        if start > self.num_blocks() || blocks.len() > self.num_blocks() - start {
            return Err(StorageError::OutOfRange);
        }
        if self.read_only.get() {
            return Err(StorageError::Device);
        }
        let per = self.run_blocks();
        let depth = depth.clamp(1, self.in_flight());
        for (c, batch) in blocks.chunks(depth * per).enumerate() {
            let first = start + c * depth * per;
            let mut reqs = [(0u16, 0u32, 0usize); IN_FLIGHT];
            // SAFETY: as in `read_runs`; `post_run` gates every frame before it is filled.
            unsafe {
                for (j, run) in batch.chunks(per).enumerate() {
                    let sector = (first + j * per) as u64 * SECTORS_PER_BLOCK;
                    reqs[j] = self.post_run(j, sector, run.len(), true)?;
                    for (k, block) in run.iter().enumerate() {
                        core::slice::from_raw_parts_mut(
                            self.run_frame(j * RUN_BLOCKS + k) as *mut u8,
                            BLOCK_SIZE,
                        )
                        .copy_from_slice(&block[..]);
                    }
                }
                self.submit_batch(&reqs[..batch.len().div_ceil(per)], true)?;
            }
        }
        Ok(())
    }

    /// Time writing back the `blocks` blocks from `start` one request per block, then in runs one
    /// request at a time, then in runs with `in_flight` requests behind each doorbell (ADR-318), in
    /// nanoseconds of the HAL's clock. The bytes written are the bytes already there. Reported,
    /// never gated.
    pub fn time_writes(&mut self, start: usize, blocks: usize) -> Option<(u64, u64, u64)> {
        let mut held = alloc::vec![0u8; blocks * BLOCK_SIZE];
        self.read_runs(start, &mut held, 1).ok()?;
        let refs: alloc::vec::Vec<&[u8; BLOCK_SIZE]> =
            held.as_chunks::<BLOCK_SIZE>().0.iter().collect();
        let t0 = H::now_ns();
        for (i, block) in refs.iter().enumerate() {
            self.write_block(start + i, &block[..]).ok()?;
        }
        let t1 = H::now_ns();
        self.write_runs(start, &refs, 1).ok()?;
        let t2 = H::now_ns();
        self.write_runs(start, &refs, self.in_flight()).ok()?;
        let t3 = H::now_ns();
        Some((
            t1.wrapping_sub(t0),
            t2.wrapping_sub(t1),
            t3.wrapping_sub(t2),
        ))
    }

    /// Time reading `blocks` blocks from `start` one request per block, then in runs one request
    /// at a time (ADR-248), then in runs with `in_flight` requests behind each doorbell (ADR-252),
    /// in nanoseconds of the HAL's clock. Reported, never gated: the numbers belong to the emulator
    /// and the host as much as to the driver.
    pub fn time_reads(&self, start: usize, blocks: usize) -> Option<(u64, u64, u64)> {
        let mut out = alloc::vec![0u8; blocks * BLOCK_SIZE];
        let t0 = H::now_ns();
        for (i, chunk) in out.as_chunks_mut::<BLOCK_SIZE>().0.iter_mut().enumerate() {
            self.read_block(start + i, chunk).ok()?;
        }
        let t1 = H::now_ns();
        self.read_runs(start, &mut out, 1).ok()?;
        let t2 = H::now_ns();
        self.read_runs(start, &mut out, self.in_flight()).ok()?;
        let t3 = H::now_ns();
        Some((
            t1.wrapping_sub(t0),
            t2.wrapping_sub(t1),
            t3.wrapping_sub(t2),
        ))
    }

    #[inline]
    fn check_block(&self, idx: usize, buf_len: usize) -> Result<u64, StorageError> {
        if buf_len != BLOCK_SIZE {
            return Err(StorageError::BadBlockSize);
        }
        if idx >= self.num_blocks() {
            return Err(StorageError::OutOfRange);
        }
        Ok(idx as u64 * SECTORS_PER_BLOCK)
    }
}

impl<H: VirtioHal, T: Transport> BlockDevice for VirtioBlk<H, T> {
    fn num_blocks(&self) -> usize {
        (self.capacity_sectors / SECTORS_PER_BLOCK) as usize
    }

    fn read_block(&self, idx: usize, buf: &mut [u8]) -> Result<(), StorageError> {
        let sector = self.check_block(idx, buf.len())?;
        // SAFETY: one request in flight; the data frame is ours and identity-mapped.
        unsafe {
            self.request(VIRTIO_BLK_T_IN, sector, true, true)?;
            let src = core::slice::from_raw_parts(self.data as *const u8, BLOCK_SIZE);
            buf.copy_from_slice(src);
        }
        Ok(())
    }

    fn write_block(&mut self, idx: usize, buf: &[u8]) -> Result<(), StorageError> {
        let sector = self.check_block(idx, buf.len())?;
        if self.read_only.get() {
            return Err(StorageError::Device);
        }
        // SAFETY: as above; the bytes are staged into the data frame, then handed to the device.
        unsafe {
            let dst = core::slice::from_raw_parts_mut(self.data as *mut u8, BLOCK_SIZE);
            dst.copy_from_slice(buf);
            self.request(VIRTIO_BLK_T_OUT, sector, true, false)
        }
    }

    fn read_run(&self, start: usize, out: &mut [u8]) -> Result<(), StorageError> {
        self.read_runs(start, out, IN_FLIGHT)
    }

    fn write_run(
        &mut self,
        start: usize,
        blocks: &[&[u8; BLOCK_SIZE]],
    ) -> Result<(), StorageError> {
        self.write_runs(start, blocks, IN_FLIGHT)
    }

    fn flush(&mut self) -> Result<(), StorageError> {
        if self.read_only.get() {
            return Err(StorageError::Device);
        }
        if !self.flush_ok {
            // No FLUSH feature: QEMU's default cache mode makes each write durable on completion, so
            // there is no separate barrier to issue. (Honest: on a device/host that reorders, this
            // path would need the feature; it is negotiated above whenever offered.)
            return Ok(());
        }
        // SAFETY: flush is a header+status chain with no data buffer.
        unsafe { self.request(VIRTIO_BLK_T_FLUSH, 0, false, false) }
    }
}

const CAP_READ: &str = "dev.blk.read";
const CAP_WRITE: &str = "dev.blk.write";

/// The invariant suite for a REAL block device, shared by every target that has one (REQ-DRV-001,
/// REQ-STOR-002, REQ-FS-001). `dev` is consumed because the last group wraps it in a
/// [`DeviceGuard`]; `expect_blocks` is the geometry the caller's VM gate attached, so a wrong
/// sector/block mapping is caught before any I/O rather than surfacing later as corrupt data.
///
/// Groups: discovery → capacity → round-trip → journal commit/recover → **the whole filesystem
/// namespace** ([`crate::fs::selftest_on`], 12 behaviors, over this device) → capability gating.
/// Returns the number of invariants proved, or `(index, name)` of the first failure.
pub fn device_suite<D: BlockDevice, F: FnMut(usize, bool, &str)>(
    dev: D,
    expect_blocks: usize,
    mut log: F,
) -> Result<usize, (usize, &'static str)> {
    let mut dev = dev;
    device_suite_gated(&mut dev, expect_blocks, true, &mut log)
}

/// As [`device_suite`], but the caller states whether the device's DMA gate refuses an unregistered
/// address. A `MemBlockDevice` has no DMA at all, so the host test passes `true` for the same reason the
/// geometry check takes a parameter: the suite asserts what the CALLER can vouch for, never a default.
pub fn device_suite_gated<D: BlockDevice, F: FnMut(usize, bool, &str)>(
    dev: &mut D,
    expect_blocks: usize,
    dma_gate_ok: bool,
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
        "virtio-blk: device discovered + initialized",
        dev.num_blocks() > 0
    );
    check!(
        "virtio-blk: capacity read matches the attached image geometry",
        dev.num_blocks() == expect_blocks
    );

    // The DMA gate is live on THIS device: its ring and data frames are registered, and an address the
    // driver never registered is refused before it could become a descriptor.
    check!(
        "virtio-blk: the DMA gate denies an unregistered descriptor address (ring and data are registered)",
        dma_gate_ok
    );

    // A write → read-back round-trip over a real virtqueue returns exactly the written bytes.
    let home = crate::storage::DATA_START + 5;
    let mut pattern = [0u8; BLOCK_SIZE];
    for (i, b) in pattern.iter_mut().enumerate() {
        *b = (i as u8) ^ 0x5a;
    }
    let mut readback = [0u8; BLOCK_SIZE];
    check!(
        "virtio-blk: write -> read-back round-trip returns the written bytes",
        dev.write_block(home, &pattern).is_ok()
            && dev.flush().is_ok()
            && dev.read_block(home, &mut readback).is_ok()
            && readback == pattern
    );

    // The write-ahead journal commits over the REAL device, and a FRESH journal recovers the committed
    // state from the device bytes alone — crash consistency over real emulated storage.
    let h1 = crate::storage::DATA_START + 10;
    let h2 = crate::storage::DATA_START + 11;
    let (mut a, mut b) = ([0u8; BLOCK_SIZE], [0u8; BLOCK_SIZE]);
    a.fill(0xA1);
    b.fill(0xB2);
    let mut journal = Journal::new();
    let committed = journal.commit(&mut *dev, &[(h1, a), (h2, b)]).is_ok();
    let mut recovered = Journal::new();
    let replayed = recovered.recover(&mut *dev) == Ok(true);
    check!(
        "virtio-blk: journal commit + fresh recover reproduce state over real storage",
        committed
            && replayed
            && recovered.read(&*dev, h1) == Ok(a)
            && recovered.read(&*dev, h2) == Ok(b)
    );

    // The filesystem namespace (REQ-FS-001) over the REAL device: the same named behaviors every
    // target proves over a RAM disk, driven through the virtqueue — which is what makes "a create is
    // atomic across a crash" a claim about hardware. Destructive by design (it reformats).
    let fs_base = n;
    match crate::fs::selftest_on(&mut *dev, |i, passed, name| log(fs_base + i, passed, name)) {
        Ok(count) => n += count,
        Err((i, name)) => return Err((fs_base + i, name)),
    }

    // A run read (ADR-248) answers exactly what block-by-block reads answer, across more blocks than
    // one request carries, and refuses a run that leaves the device.
    {
        let base = crate::storage::DATA_START + 30;
        let mut ok = true;
        for i in 0..13usize {
            let mut b = [0u8; BLOCK_SIZE];
            b.iter_mut()
                .enumerate()
                .for_each(|(j, x)| *x = (i * 31 + j) as u8);
            ok &= dev.write_block(base + i, &b).is_ok();
        }
        let mut run = alloc::vec![0u8; 13 * BLOCK_SIZE];
        ok &= dev.read_run(base, &mut run).is_ok();
        for i in 0..13usize {
            let mut one = [0u8; BLOCK_SIZE];
            ok &= dev.read_block(base + i, &mut one).is_ok()
                && one[..] == run[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
        }
        let n = dev.num_blocks();
        let mut over = alloc::vec![0u8; 2 * BLOCK_SIZE];
        ok &= dev.read_run(n - 1, &mut over) == Err(StorageError::OutOfRange);
        check!(
            "virtio-blk: a run read answers what block reads answer, and refuses a run off the device",
            ok
        );
    }

    // Several runs in flight behind one doorbell (ADR-252) answer what block reads answer: 31
    // blocks are one full batch of four runs of six and a second batch of a six and a one, so
    // both a full and a short batch, and a short run inside one, are read.
    {
        let base = crate::storage::DATA_START + 50;
        let blocks = IN_FLIGHT * RUN_BLOCKS + RUN_BLOCKS + 1;
        let mut ok = true;
        for i in 0..blocks {
            let mut b = [0u8; BLOCK_SIZE];
            b.iter_mut()
                .enumerate()
                .for_each(|(j, x)| *x = (i * 53 + j * 7 + 11) as u8);
            ok &= dev.write_block(base + i, &b).is_ok();
        }
        let mut runs = alloc::vec![0u8; blocks * BLOCK_SIZE];
        ok &= dev.read_run(base, &mut runs).is_ok();
        for i in 0..blocks {
            let mut one = [0u8; BLOCK_SIZE];
            ok &= dev.read_block(base + i, &mut one).is_ok()
                && one[..] == runs[i * BLOCK_SIZE..(i + 1) * BLOCK_SIZE];
        }
        // ADR-318: the same blocks rewritten as ONE run, each read back alone; a run that
        // leaves the device is refused.
        let new: alloc::vec::Vec<u8> = runs.iter().map(|b| !b).collect();
        let refs: alloc::vec::Vec<&[u8; BLOCK_SIZE]> =
            new.as_chunks::<BLOCK_SIZE>().0.iter().collect();
        ok &= dev.write_run(base, &refs).is_ok() && dev.flush().is_ok();
        for (i, want) in refs.iter().enumerate() {
            let mut one = [0u8; BLOCK_SIZE];
            ok &= dev.read_block(base + i, &mut one).is_ok() && one == **want;
        }
        ok &= dev.write_run(dev.num_blocks() - 1, &refs[..2]) == Err(StorageError::OutOfRange);
        check!(
            "virtio-blk: runs in flight behind one doorbell answer what block reads answer",
            ok
        );
    }

    // Capability gating over the REAL device (REQ-DRV-002): no capability → no bytes move; a write
    // capability's bytes land. The same authority mechanism as every other Aletheia effect.
    let capblk = crate::storage::DATA_START + 20;
    let mut engine = CapEngine::new(0x5171_0b1c, 1_000_000);
    let read_cap = engine.mint("virtio-test", CAP_READ, Scope::All, Constraints::none());
    let write_cap = engine.mint("virtio-test", CAP_WRITE, Scope::All, Constraints::none());
    let mut guard = DeviceGuard::new(&mut *dev, CAP_READ, CAP_WRITE);
    let mut deny_buf = [0u8; BLOCK_SIZE];
    deny_buf.fill(0xEE);
    let denied = guard.write_block(&engine, &[], capblk, &deny_buf) == Err(DeviceError::Denied);
    // With no offered capability the device was never touched; confirm via an authorized read.
    let mut after_deny = [0u8; BLOCK_SIZE];
    let read_ok = guard
        .read_block(&engine, &[read_cap], capblk, &mut after_deny)
        .is_ok();
    let unchanged = after_deny.iter().all(|&x| x != 0xEE);
    // With the write capability the bytes actually land and read back.
    let mut landed = [0u8; BLOCK_SIZE];
    landed.fill(0x7c);
    let wrote = guard
        .write_block(&engine, &[read_cap, write_cap], capblk, &landed)
        .is_ok();
    let mut verify = [0u8; BLOCK_SIZE];
    let verified = guard
        .read_block(&engine, &[read_cap], capblk, &mut verify)
        .is_ok()
        && verify == landed;
    check!(
        "virtio-blk: capability-gated I/O to the real device (deny moves nothing; grant lands)",
        denied && read_ok && unchanged && wrote && verified
    );

    Ok(n)
}
