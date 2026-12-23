//! PCI on aarch64: the TARGET half of the seam (ADR-074). The transport lives once in
//! `kernel_core::virtiopci`; this file supplies what is genuinely this machine:
//!
//! * **ECAM configuration space** at the base the device tree DECLARES for the host bridge
//!   (0x3f00_0000 on the virt machine with highmem-ecam off) - no ports, no MCFG hunt.
//!
//! * **BAR assignment by the kernel itself.** Bare-metal `-kernel` boot runs NO PCI firmware,
//!   so nothing programmed the BARs: this kernel sizes each memory BAR (the all-ones probe),
//!   assigns addresses from the platform's MMIO window, and only then enables decoding +
//!   bus master. A bare-metal kernel is its own BAR allocator or nothing uses the bus.
//!   Assignment lands inside the Device-mapped GiB the identity map already covers, so the
//!   resolved regions need no dynamic mapping - map_region is identity here.
use crate::dtb::PcieDt;
use kernel_core::virtioblk;
use kernel_core::virtiopci::{self, Bdf, PciEnv};

/// One function's view of ECAM space. Bus 0 only: the virt root complex has no root ports,
/// so every present device is bus 0 and a deeper walk would be code with no machine to run on.
pub struct Ecam {
    base: usize,
}

impl Ecam {
    pub const fn new(base: usize) -> Self {
        Ecam { base }
    }

    fn addr(bdf: Bdf, reg: u8) -> usize {
        ((bdf.bus as usize) << 20)
            | ((bdf.device as usize) << 15)
            | ((bdf.function as usize) << 12)
            | (reg as usize & 0xFC)
    }
}

impl PciEnv for Ecam {
    unsafe fn read32(&self, bdf: Bdf, reg: u8) -> u32 {
        if bdf.bus != 0 {
            return 0xFFFF_FFFF;
        }
        // SAFETY: the ECAM window was declared by the device tree and bounds-checked at
        // construction; every bus-0 offset lies inside it.
        unsafe { core::ptr::read_volatile((self.base + Self::addr(bdf, reg)) as *const u32) }
    }

    unsafe fn write32(&self, bdf: Bdf, reg: u8, value: u32) {
        if bdf.bus != 0 {
            return;
        }
        // SAFETY: as above; callers know the register is writable.
        unsafe { core::ptr::write_volatile((self.base + Self::addr(bdf, reg)) as *mut u32, value) }
    }

    fn map_region(&self, pa: u64, len: usize) -> Option<usize> {
        // Assigned BARs live in the peripheral GiB the identity map covers; anything else is
        // refused rather than dynamically mapped - this rung needs no second mapping path.
        let pa = pa as usize;
        let end = pa.checked_add(len)?;
        (end <= crate::vm::GIB && crate::vm::is_mapped_identity(pa)).then_some(pa)
    }
}

/// Where assigned BARs land: inside the PCIe MMIO window the DT ranges declare (its first
/// megabyte is left alone - QEMU reserves nothing there, but distance is cheap insurance).
pub const BAR_ASSIGN_BASE: usize = 0x1000_0000 + 0x10_0000;

/// Size and assign EVERY memory BAR of one function from a bump cursor. Returns the new
/// cursor. Refuses when the window cannot hold a BAR or a BAR names I/O space (fail closed).
/// # Safety
/// The caller owns this function's configuration space at this moment.
pub unsafe fn assign_bars(env: &Ecam, bdf: Bdf, cursor: &mut usize) -> Result<(), &'static str> {
    let mut upper_half = false;
    for index in 0..6u8 {
        if core::mem::take(&mut upper_half) {
            continue; // the high dword of the 64-bit BAR handled on the previous index
        }
        let raw = unsafe { env.read32(bdf, virtiopci::CFG_BAR0 + index * 4) };
        // A raw 0 is NOT "unimplemented": a 32-bit non-prefetchable memory BAR at base 0 reads
        // 0 too (the e1000's BAR0, ADR-226). Only the size probe below can tell them apart.
        if raw & 1 != 0 {
            // I/O-space BAR (legacy ports on e1000 and ich9-ahci, ADR-226): left unassigned, and
            // never decoded - `enable_bus_master` sets memory space and bus master, not I/O space.
            continue;
        }
        let size = unsafe { virtiopci::bar_size(env, bdf, index)? };
        upper_half = (raw >> 1) & 3 == 2;
        if size == 0 {
            continue;
        }
        if size > (1 << 30) {
            return Err("a memory BAR larger than 1 GiB does not fit this window");
        }
        let align = size as usize;
        let assigned = (*cursor + align - 1) & !(align - 1);
        let end = assigned.checked_add(size as usize).ok_or("BAR overflow")?;
        if end >= crate::vm::GIB {
            return Err("the MMIO window cannot hold this BAR");
        }
        unsafe { virtiopci::bar_assign(env, bdf, index, assigned as u64) };
        *cursor = end;
        if (raw >> 1) & 3 == 2 {
            // 64-bit BAR: the pair's second half is consumed by the probe above; leave it
            // zero - our assignments are below 4 GiB by construction.
            unsafe { env.write32(bdf, virtiopci::CFG_BAR0 + index * 4 + 4, 0) };
        }
    }
    Ok(())
}

/// The concrete PCI-transport block device this target hands its suites.
pub type PciBlkDevice = virtioblk::VirtioBlk<crate::virtio::Aarch64Virtio, virtiopci::PciTransport>;

/// A block device brought up over virtio-pci, plus what its boot log line needs.
pub struct PciBlk {
    pub dev: PciBlkDevice,
    pub bdf: Bdf,
}

/// Find the FIRST virtio block function behind the host bridge, give it BARs, and initialize
/// the shared driver on it. None = none attached (graceful skip).
/// # Safety
/// Walks ECAM and programs the found function's BARs/command register exclusively.
pub unsafe fn open_block(pcie: &PcieDt) -> Option<PciBlk> {
    let env = Ecam::new(pcie.ecam_base);
    let bdf = unsafe {
        virtiopci::find_virtio_nth(
            &env,
            &[
                virtiopci::DEVICE_BLK_MODERN,
                virtiopci::DEVICE_BLK_TRANSITIONAL,
            ],
            0,
        )
    }?;
    let mut cursor = BAR_ASSIGN_BASE;
    unsafe { assign_bars(&env, bdf, &mut cursor).ok()? };
    let transport = unsafe { virtiopci::PciTransport::new(&env, bdf).ok()? };
    kprintln!(
        "[smmu] pci {:02x}:{:02x}.{} blk regions common@{:#x} notify@{:#x} device@{:#x} mult={}",
        bdf.bus,
        bdf.device,
        bdf.function,
        transport.regions().0,
        transport.regions().1,
        transport.regions().2,
        transport.regions().3
    );
    let (dev, _report) = unsafe { virtioblk::VirtioBlk::init(transport).ok()? };
    Some(PciBlk { dev, bdf })
}

/// Where the NVMe controller's BARs land: 16 MiB above the virtio-blk-pci assignments, so the two
/// bump cursors can never hand out overlapping windows.
const NVME_BAR_BASE: usize = BAR_ASSIGN_BASE + 0x0100_0000;

/// This target's NVMe driver (ADR-223): the shared driver over BAR0 in the identity window.
pub type Nvme = kernel_core::nvme::Nvme<crate::virtio::Aarch64Virtio, kernel_core::nvme::MmioRegs>;

/// An opened NVMe controller: the driver, its init report, its function, and why its completions are
/// polled when they cannot be interrupt-driven (ADR-264).
pub type OpenedNvme = (
    Nvme,
    kernel_core::nvme::NvmeReport,
    Bdf,
    Option<&'static str>,
);

/// Find the first NVM Express function (by class code, any vendor), give it BARs, enable decoding
/// and bus master, and initialize the shared driver. `None` = no controller (graceful skip);
/// `Some(Err)` = a controller is present and was refused. The last tuple field is why its
/// completions are polled, when they cannot be interrupt-driven.
/// # Safety
/// Walks ECAM and programs the found function's BARs and command register exclusively.
pub unsafe fn open_nvme(
    pcie: &PcieDt,
    v2m_base: Option<usize>,
) -> Option<Result<OpenedNvme, &'static str>> {
    let env = Ecam::new(pcie.ecam_base);
    let bdf = unsafe { virtiopci::find_class_nth(&env, virtiopci::CLASS_NVME, 0) }?;
    let mut cursor = NVME_BAR_BASE;
    Some((|| {
        unsafe { assign_bars(&env, bdf, &mut cursor)? };
        unsafe { virtiopci::enable_bus_master(&env, bdf) };
        let base = virtiopci::bar_base_pa(&env, bdf, 0)? as usize;
        // BAR0 must hold the registers and the first doorbells (two pages at the minimum stride).
        let base = env
            .map_region(base as u64, 0x2000)
            .ok_or("nvme BAR0 is outside the identity window")?;
        // The I/O completion queue interrupts on its own MSI-X entry, a message to the GICv2m
        // frame the device tree declares (ADR-264). A board without one (GICv3, ITS) or a function
        // that cannot take it is not a failed boot (ADR-228): the queue is created polled and the
        // reason is carried to the boot log, so a wait is never armed on a wake that cannot come.
        let armed = crate::devirq::claim_nvme(v2m_base).and_then(|msg| unsafe {
            virtiopci::enable_msix_entry(
                &env,
                bdf,
                crate::devirq::NVME_IO_ENTRY,
                msg.address,
                msg.data,
            )
        });
        let (entry, reason) = match armed {
            Ok(_) => (Some(crate::devirq::NVME_IO_ENTRY), None),
            Err(why) => {
                crate::devirq::release_nvme();
                (None, Some(why))
            }
        };
        let (dev, report) =
            unsafe { Nvme::init_with_io_vector(kernel_core::nvme::MmioRegs::new(base), entry)? };
        Ok((dev, report, bdf, reason))
    })())
}

/// Blocks on the NVMe image the VM gate attaches (1 MiB).
const NVME_GATE_BLOCKS: usize = 256;

/// Prove the shared NVMe driver against this machine's controller. `Ok(0)` = none attached.
pub fn nvme_selftest() -> Result<u32, (u32, &'static str)> {
    let Some(disc) = crate::smmu::discovery() else {
        kprintln!("[nvme] no device tree PCIe declaration (skipped)");
        return Ok(0);
    };
    // SAFETY: nothing else owns the NVMe function's configuration space during boot.
    let opened = unsafe { open_nvme(&disc.pcie, disc.v2m_base) };
    let (mut dev, rep, bdf, fallback) = match opened {
        None => {
            kprintln!("[nvme] no controller (skipped)");
            return Ok(0);
        }
        Some(Err(e)) => {
            kprintln!("[nvme] init refused: {}", e);
            return Err((0, "nvme controller initialization"));
        }
        Some(Ok(t)) => t,
    };
    kernel_core::nvme::log_report(&rep, bdf.bus, bdf.device, bdf.function, &mut |s| {
        kprintln!("{}", s)
    });
    // A namespace that holds a model makes this machine an inference engine (ADR-275). Asked HERE,
    // before the suite below, which expects its own scratch image.
    kernel_core::appliance::enter_if_model::<crate::hal::Aarch64Hal>(
        &dev,
        crate::uart::getc,
        crate::uart::putc,
        crate::heap::used_bytes,
        crate::heap::grow,
        &crate::smp::CREW,
        &mut crate::netstatic::ModelDoor,
    );
    // The polled invariants first, unchanged: they prove the driver itself.
    let polled = match kernel_core::nvme::device_suite(&mut dev, NVME_GATE_BLOCKS, &mut suite_log) {
        Ok(n) => n,
        Err((i, name)) => return Err((i as u32, name)),
    };
    // Run reads timed on this machine, polled, before any wait is armed (ADR-291). Never gated.
    kernel_core::nvme::log_read_times(&dev, kernel_core::storage::DATA_START + 30, &mut |l| {
        kprintln!("{}", l)
    });
    // Run writes too (ADR-296), over what the blocks already hold.
    kernel_core::nvme::log_write_times(&mut dev, kernel_core::storage::DATA_START + 30, &mut |l| {
        kprintln!("{}", l)
    });
    // Then the same controller's completions wake the CPU, or a polled fallback that is named,
    // counted and printed, never silent (ADR-264). An armed vector that never fires still fails.
    let verdict = match fallback {
        None => {
            if let Err(e) = dev.set_completion_wait(Some(crate::devirq::wait_nvme)) {
                return Err((polled as u32 + 1, e));
            }
            crate::devirq::with_window(|| {
                kernel_core::nvme::interrupt_suite(
                    &dev,
                    polled,
                    &crate::devirq::probe_nvme,
                    &mut suite_log,
                )
            })
            .inspect(|_| {
                kernel_core::devirq::completion_line(
                    "nvme",
                    &alloc::format!("GICv2m MSI-X, table entry {}", dev.io_vector().unwrap_or(0)),
                    None,
                    crate::devirq::probe_nvme(),
                    &mut |l| kprintln!("{}", l),
                );
            })
        }
        Some(reason) => {
            kernel_core::devirq::completion_line(
                "nvme",
                "",
                Some(reason),
                Default::default(),
                &mut |l| kprintln!("{}", l),
            );
            kernel_core::nvme::fallback_suite(&dev, polled, reason, &mut suite_log)
        }
    };
    match verdict {
        Ok(n) => Ok((polled + n) as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// Where e1000 and AHCI BARs land: 32 and 48 MiB above the virtio-blk-pci window (ADR-226).
const E1000_BAR_BASE: usize = BAR_ASSIGN_BASE + 0x0200_0000;
const AHCI_BAR_BASE: usize = BAR_ASSIGN_BASE + 0x0300_0000;

/// Give `bdf` its memory BARs from `cursor`, enable decoding and bus master, return BAR `bar`'s
/// base inside the identity window (at least `len` bytes).
/// # Safety
/// The caller owns this function's configuration space.
unsafe fn open_bar(
    env: &Ecam,
    bdf: Bdf,
    cursor: usize,
    bar: u8,
    len: usize,
) -> Result<usize, &'static str> {
    let mut c = cursor;
    unsafe { assign_bars(env, bdf, &mut c)? };
    unsafe { virtiopci::enable_bus_master(env, bdf) };
    let pa = virtiopci::bar_base_pa(env, bdf, bar)?;
    env.map_region(pa, len)
        .ok_or("BAR is outside the identity window")
}

fn suite_log(n: usize, passed: bool, name: &str) {
    if passed {
        kprintln!("  [pass {:>2}] {}", n, name);
    } else {
        kprintln!("  [FAIL {:>2}] {}", n, name);
    }
}

/// The e1000 as this target holds it.
pub type E1000 =
    kernel_core::e1000::E1000<crate::virtio::Aarch64Virtio, kernel_core::e1000::MmioRegs>;

/// The shared e1000 driver on aarch64 (ADR-224, ADR-226). `Ok((0, None))` = no controller.
/// The device is handed back when its suite holds, so the console can keep it (ADR-235).
pub fn e1000_selftest() -> Result<(u32, Option<E1000>), (u32, &'static str)> {
    intel_nic_selftest(&kernel_core::e1000::DEVICE_IDS, "e1000", E1000_BAR_BASE)
}

/// The same driver over an 82574L (QEMU `e1000e`, ADR-254), BARs 80 MiB above the virtio-blk-pci
/// window. The device is dropped (quiesced) after its suite. `Ok(0)` = none attached.
pub fn e1000e_selftest() -> Result<u32, (u32, &'static str)> {
    intel_nic_selftest(
        &kernel_core::e1000::DEVICE_IDS_82574,
        "e1000e",
        BAR_ASSIGN_BASE + 0x0500_0000,
    )
    .map(|(n, _)| n)
}

fn intel_nic_selftest(
    ids: &[u16],
    tag: &str,
    bar_base: usize,
) -> Result<(u32, Option<E1000>), (u32, &'static str)> {
    use kernel_core::e1000;
    let Some(disc) = crate::smmu::discovery() else {
        return Ok((0, None));
    };
    let env = Ecam::new(disc.pcie.ecam_base);
    // SAFETY: walks ECAM only.
    let found = unsafe { virtiopci::enumerate_bus0(&env) }
        .into_iter()
        .find(|&(_, v, d)| v == e1000::VENDOR_INTEL && ids.contains(&d));
    let Some((bdf, _, id)) = found else {
        kprintln!("[{}] no controller (skipped)", tag);
        return Ok((0, None));
    };
    // SAFETY: this boot owns the function; BAR0 is mapped device memory in the identity window.
    let opened = unsafe {
        open_bar(&env, bdf, bar_base, 0, 0x6000).and_then(|b| E1000::init(e1000::MmioRegs::new(b)))
    };
    let dev = match opened {
        Ok(d) => d,
        Err(e) => {
            kprintln!("[{}] init refused: {}", tag, e);
            return Err((0, "e1000 controller initialization"));
        }
    };
    let m = dev.mac();
    kprintln!(
        "[{}] controller @ PCI {:02x}:{:02x}.{} id {:#06x} mac {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        tag, bdf.bus, bdf.device, bdf.function, id, m[0], m[1], m[2], m[3], m[4], m[5]
    );
    match e1000::device_suite(&dev, &mut suite_log) {
        Ok(n) => Ok((n as u32, Some(dev))),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// The shared AHCI driver on aarch64 (ADR-225, ADR-226). `Ok(0)` = no controller.
pub fn ahci_selftest() -> Result<u32, (u32, &'static str)> {
    use kernel_core::ahci;
    let Some(disc) = crate::smmu::discovery() else {
        return Ok(0);
    };
    let env = Ecam::new(disc.pcie.ecam_base);
    // SAFETY: walks ECAM only.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&env, 0x01_06_01, 0) }) else {
        kprintln!("[ahci] no controller (skipped)");
        return Ok(0);
    };
    // SAFETY: this boot owns the function; ABAR (BAR5) is mapped device memory.
    let opened = unsafe {
        open_bar(&env, bdf, AHCI_BAR_BASE, 5, 0x1100).and_then(|b| {
            let regs = ahci::MmioRegs::new(b);
            let mut disks = alloc::vec::Vec::new();
            for p in ahci::disk_ports(&regs) {
                let d = match ahci::AhciDisk::<crate::virtio::Aarch64Virtio, _>::open(regs, p) {
                    Err(ahci::NOT_ATA) => continue, // a CD-ROM or other non-disk port
                    r => r?,
                };
                kprintln!(
                    "[ahci] port {} serial \"{}\" {} x {} B{}",
                    p,
                    core::str::from_utf8(d.serial()).unwrap_or("?").trim(),
                    d.sectors(),
                    d.sector_bytes(),
                    if d.is_scratch() { " (scratch)" } else { "" }
                );
                disks.push(d);
            }
            Ok(disks)
        })
    };
    let mut disks = match opened {
        Ok(d) => d,
        Err(e) => {
            kprintln!("[ahci] init refused: {}", e);
            return Err((0, "ahci controller initialization"));
        }
    };
    // A disk that holds a model makes this machine an inference engine (ADR-275). Every disk is
    // asked, because the model may be on any of them.
    for disk in &disks {
        kernel_core::appliance::enter_if_model::<crate::hal::Aarch64Hal>(
            disk,
            crate::uart::getc,
            crate::uart::putc,
            crate::heap::used_bytes,
            crate::heap::grow,
            &crate::smp::CREW,
            &mut crate::netstatic::ModelDoor,
        );
    }
    // The polled invariants first, unchanged: they prove the driver itself.
    let polled = match ahci::device_suite(&mut disks, 256, &mut suite_log) {
        Ok(n) => n,
        Err((i, name)) => return Err((i as u32, name)),
    };
    // Run reads timed on this machine, polled, before any wait is armed (ADR-297). Never gated.
    ahci::log_read_times(&disks, &mut |l| kprintln!("{}", l));
    // Then completions wake the CPU, or a polled fallback that is named, counted and printed,
    // never silent (ADR-264).
    let armed = crate::devirq::claim_ahci(disc.v2m_base).and_then(|msg| {
        // SAFETY: this boot owns the function and no command is in flight.
        unsafe { virtiopci::enable_msi(&env, bdf, msg.address, msg.data as u16) }
    });
    let verdict = match armed {
        Ok(()) => {
            let mut waits = Ok(());
            for d in disks.iter_mut() {
                d.enable_interrupts();
                waits = waits.and(d.set_completion_wait(Some(crate::devirq::wait_ahci)));
            }
            match waits {
                Ok(()) => crate::devirq::with_window(|| {
                    ahci::interrupt_suite(
                        &disks,
                        polled,
                        &crate::devirq::probe_ahci,
                        &mut suite_log,
                    )
                })
                .inspect(|_| {
                    kernel_core::devirq::completion_line(
                        "ahci",
                        "GICv2m MSI",
                        None,
                        crate::devirq::probe_ahci(),
                        &mut |l| kprintln!("{}", l),
                    );
                }),
                Err(e) => Err((polled + 1, e)),
            }
        }
        Err(reason) => {
            kernel_core::devirq::completion_line(
                "ahci",
                "",
                Some(reason),
                Default::default(),
                &mut |l| kprintln!("{}", l),
            );
            ahci::fallback_suite(&disks, polled, reason, &mut suite_log)
        }
    };
    match verdict {
        Ok(n) => Ok((polled + n) as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// xHCI BARs 64 MiB above the virtio-blk-pci window, clear of NVMe, e1000 and AHCI (ADR-253).
const XHCI_BAR_BASE: usize = BAR_ASSIGN_BASE + 0x0400_0000;

/// The shared xHCI driver on aarch64 (ADR-253). `Ok(0)` = no controller, or nothing connected.
pub fn xhci_selftest() -> Result<u32, (u32, &'static str)> {
    use kernel_core::xhci;
    let Some(disc) = crate::smmu::discovery() else {
        return Ok(0);
    };
    let env = Ecam::new(disc.pcie.ecam_base);
    // SAFETY: walks ECAM only.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&env, xhci::CLASS_XHCI, 0) }) else {
        kprintln!("[xhci] no controller (skipped)");
        return Ok(0);
    };
    // SAFETY: boot owns the function; BAR0 is mapped as device memory.
    let base = match unsafe { open_bar(&env, bdf, XHCI_BAR_BASE, 0, xhci::MAP_LEN) } {
        Ok(b) => b,
        Err(e) => {
            kprintln!("[xhci] BAR refused: {}", e);
            return Err((0, "xhci controller BAR"));
        }
    };
    kprintln!(
        "[xhci] controller @ PCI {:02x}:{:02x}.{}",
        bdf.bus,
        bdf.device,
        bdf.function
    );
    // SAFETY: `base` is the mapped BAR0, MAP_LEN bytes; frames come from this kernel's allocator.
    let r = unsafe {
        xhci::device_suite::<crate::virtio::Aarch64Virtio, _, _>(
            kernel_core::nvme::MmioRegs::new(base),
            xhci::MAP_LEN,
            &mut suite_log,
        )
    };
    match r {
        Ok(0) => {
            kprintln!("[xhci] no boot keyboard found (skipped)");
            Ok(0)
        }
        Ok(n) => Ok(n as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// Re-open the first xHCI controller after its suite halted it and keep it as console input, with
/// its first boot keyboard if one is there (ADR-256, ADR-290). `None` = no controller, or one that
/// did not come up (printed).
#[cfg(feature = "interactive")]
pub fn xhci_keep() -> Option<
    kernel_core::xhci::KeyboardInput<crate::virtio::Aarch64Virtio, kernel_core::nvme::MmioRegs>,
> {
    use kernel_core::xhci;
    let disc = crate::smmu::discovery()?;
    let env = Ecam::new(disc.pcie.ecam_base);
    // SAFETY: walks ECAM only.
    let bdf = unsafe { virtiopci::find_class_nth(&env, xhci::CLASS_XHCI, 0) }?;
    // SAFETY: boot owns the function; the same BAR assignment the suite made, mapped again.
    let base = unsafe { open_bar(&env, bdf, XHCI_BAR_BASE, 0, xhci::MAP_LEN) }.ok()?;
    // SAFETY: `base` is the mapped BAR0; frames come from this kernel's allocator and are never
    // freed while the controller holds them.
    let up = unsafe {
        xhci::Xhci::<crate::virtio::Aarch64Virtio, _>::init(
            kernel_core::nvme::MmioRegs::new(base),
            xhci::MAP_LEN,
        )
    };
    let mut x = match up {
        Ok((x, _)) => x,
        Err(e) => {
            kprintln!("[xhci] controller not kept: {:?}", e);
            return None;
        }
    };
    // No keyboard, or one that refused, still keeps the controller: one may be plugged in later.
    // SAFETY: the controller is running.
    let kb = unsafe { x.bind_keyboard() }.unwrap_or_else(|(stage, e)| {
        kprintln!("[xhci] keyboard not kept: {:?} refused ({:?})", stage, e);
        None
    });
    Some(xhci::KeyboardInput::new(x, kb))
}

/// HDA BARs 96 MiB above the virtio-blk-pci window, clear of every other driver's (ADR-258).
const HDA_BAR_BASE: usize = BAR_ASSIGN_BASE + 0x0600_0000;

/// The shared HD Audio driver on aarch64 (ADR-258). `Ok(0)` = no controller, codec or output path.
pub fn hda_selftest() -> Result<u32, (u32, &'static str)> {
    use kernel_core::hda;
    let Some(disc) = crate::smmu::discovery() else {
        return Ok(0);
    };
    let env = Ecam::new(disc.pcie.ecam_base);
    // SAFETY: walks ECAM only.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&env, hda::CLASS_HDA, 0) }) else {
        kprintln!("[hda] no controller (skipped)");
        return Ok(0);
    };
    // SAFETY: boot owns the function; BAR0 is mapped as device memory.
    let base = match unsafe { open_bar(&env, bdf, HDA_BAR_BASE, 0, hda::MAP_LEN) } {
        Ok(b) => b,
        Err(e) => {
            kprintln!("[hda] BAR refused: {}", e);
            return Err((0, "hda controller BAR"));
        }
    };
    kprintln!(
        "[hda] controller @ PCI {:02x}:{:02x}.{}",
        bdf.bus,
        bdf.device,
        bdf.function
    );
    // SAFETY: `base` is the mapped BAR0, MAP_LEN bytes; frames come from this kernel's allocator.
    let r = unsafe {
        hda::device_suite::<crate::virtio::Aarch64Virtio, _, _>(
            hda::MmioRegs::new(base),
            hda::MAP_LEN,
            &mut suite_log,
            &mut |rep, path, buffers| {
                match path {
                Some(p) => kprintln!(
                    "[hda] gcap {:#06x} ({} in, {} out), codecs {:#x}; codec {} vendor {:#010x}: afg {} dac {} pin {}; {} buffers played",
                    rep.gcap, rep.input_streams, rep.output_streams, rep.codecs, p.cad, p.vendor, p.afg, p.dac, p.pin, buffers
                ),
                None => kprintln!(
                    "[hda] gcap {:#06x}, codecs {:#x}: no codec with an output path (skipped)",
                    rep.gcap, rep.codecs
                ),
            }
            },
        )
    };
    match r {
        Ok(n) => Ok(n as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}
