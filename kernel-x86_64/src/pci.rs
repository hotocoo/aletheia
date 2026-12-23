//! PCI on x86-64: the TARGET half of the seam (REQ-DRV-005, ADR-037). The transport itself -
//! capability walk, region resolution, the modern register protocol - lives ONCE in
//! \`kernel_core::virtiopci\` (ADR-074): a second consumer (ARM's SMMUv3 rung behind ECAM) made
//! a single copy the cheaper shape, exactly as ADR-036 did for the MMIO driver.
//!
//! What remains here is what is genuinely x86-64:
//!
//! * **Config space through the legacy ports** (\`0xCF8\` address / \`0xCFC\` data). ECAM would
//!   require finding the MCFG table first; the ports work on every x86 machine QEMU emulates
//!   and need nothing from ACPI.
//! * **The mapping policy**: q35 places 64-bit BARs ABOVE 4 GiB, outside the kernel's boot-time
//!   map, so each resolved region goes through \`vm::map_device_range\`, whose admission check
//!   refuses RAM the frame allocator owns (\`MapFault::PhysIsRam\`, ADR-037) - a driver maps its
//!   own registers and cannot alias a task's frame as MMIO while doing it. Pages the boot map
//!   already covers are left as they are.
//! * **Named lookups**: bus-0 enumeration and per-kind finders with the signatures the rest of
//!   this crate already speaks.

use crate::vm;
use kernel_core::virtiopci::{self, PciEnv};

/// Legacy configuration-space access ports.
const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;
#[cfg(feature = "input-msix")]
const CAP_ID_MSIX: u8 = 0x11;
#[cfg(feature = "input-msix")]
const MSIX_FLAGS: u8 = 0x02;
#[cfg(feature = "input-msix")]
const MSIX_TABLE: u8 = 0x04;
#[cfg(feature = "input-msix")]
const MSIX_ENABLE: u16 = 1 << 15;
#[cfg(feature = "input-msix")]
const MSIX_FUNCTION_MASK: u16 = 1 << 14;
#[cfg(feature = "input-msix")]
const PCI_COMMAND_INTX_DISABLE: u32 = 1 << 10;

#[inline]
unsafe fn outl(port: u16, value: u32) {
    // SAFETY: caller names a port it owns; \`out dx, eax\` has no memory effects.
    unsafe {
        core::arch::asm!(
            "out dx, eax",
            in("dx") port,
            in("eax") value,
            options(nomem, nostack, preserves_flags)
        );
    }
}

#[inline]
unsafe fn inl(port: u16) -> u32 {
    let value: u32;
    // SAFETY: as above.
    unsafe {
        core::arch::asm!("in eax, dx", out("eax") value, in("dx") port, options(nomem, nostack, preserves_flags))
    };
    value
}

/// The bus seam: legacy ports + this target's mapping rule.
pub struct Ports;

impl PciEnv for Ports {
    unsafe fn read32(&self, bdf: virtiopci::Bdf, reg: u8) -> u32 {
        let addr = 1u32 << 31
            | (bdf.bus as u32) << 16
            | (bdf.device as u32) << 11
            | (bdf.function as u32) << 8
            | (reg as u32 & 0xFC);
        // SAFETY: the caller names a configuration register on a function it may touch.
        unsafe {
            outl(CONFIG_ADDRESS, addr);
            inl(CONFIG_DATA)
        }
    }

    unsafe fn write32(&self, bdf: virtiopci::Bdf, reg: u8, value: u32) {
        let addr = 1u32 << 31
            | (bdf.bus as u32) << 16
            | (bdf.device as u32) << 11
            | (bdf.function as u32) << 8
            | (reg as u32 & 0xFC);
        // SAFETY: the caller knows the register is writable on this function.
        unsafe {
            outl(CONFIG_ADDRESS, addr);
            outl(CONFIG_DATA, value);
        }
    }

    fn map_region(&self, pa: u64, len: usize) -> Option<usize> {
        // SAFETY: map_device_range admits only device memory (it refuses allocator-owned RAM)
        // and is idempotent over pages already mapped.
        if vm::map_device_range(pa as usize, len) {
            Some(pa as usize)
        } else {
            None
        }
    }
}

/// A bus/device/function triple.
pub type Bdf = virtiopci::Bdf;
/// The virtio-pci transport, resolved through [Ports].
pub type PciTransport = virtiopci::PciTransport;

/// Scan bus 0 for a virtio block function. Returns its BDF, or None when none is attached —
/// the same graceful-skip path the MMIO targets have.
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn find_virtio_blk() -> Option<Bdf> {
    unsafe { find_virtio_blk_nth(0) }
}

/// Scan bus 0 for the nth (0-based) virtio block function — the PCI twin of
/// \`virtioblk::probe_nth\`: a scratch disk AND a persistent one ride the same bus (REQ-STOR-003).
/// Function order on the bus is the ordering; QEMU assigns slots in command order.
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn find_virtio_blk_nth(nth: usize) -> Option<Bdf> {
    unsafe {
        virtiopci::find_virtio_nth(
            &Ports,
            &[
                virtiopci::DEVICE_BLK_MODERN,
                virtiopci::DEVICE_BLK_TRANSITIONAL,
            ],
            nth,
        )
    }
}

/// Scan bus 0 for the nth virtio NETWORK function.
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn find_virtio_net_nth(nth: usize) -> Option<Bdf> {
    unsafe {
        virtiopci::find_virtio_nth(
            &Ports,
            &[
                virtiopci::DEVICE_NET_MODERN,
                virtiopci::DEVICE_NET_TRANSITIONAL,
            ],
            nth,
        )
    }
}

/// Scan bus 0 for the nth virtio GPU function (REQ-GFX-001).
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn find_virtio_gpu_nth(nth: usize) -> Option<Bdf> {
    unsafe { virtiopci::find_virtio_nth(&Ports, &[virtiopci::DEVICE_GPU_MODERN], nth) }
}

/// Scan bus 0 for the nth virtio ENTROPY function (REQ-SEC-TLS-011, ADR-153).
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn find_virtio_rng_nth(nth: usize) -> Option<Bdf> {
    unsafe {
        virtiopci::find_virtio_nth(
            &Ports,
            &[
                virtiopci::DEVICE_RNG_MODERN,
                virtiopci::DEVICE_RNG_TRANSITIONAL,
            ],
            nth,
        )
    }
}

/// Scan bus 0 for the nth virtio INPUT function (ALET-P2-021 hardware rung, ADR-080).
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn find_virtio_input_nth(nth: usize) -> Option<Bdf> {
    unsafe { virtiopci::find_virtio_nth(&Ports, &[virtiopci::DEVICE_INPUT_MODERN], nth) }
}

/// Enumerate EVERY present function on bus 0 — \`(bdf, vendor, device id)\`, slot order. The
/// VT-d programming path needs the whole picture: a context table is per-FUNCTION, and a
/// function the programmer never saw is a function DMA-ing outside the contract.
///
/// # Safety
/// Touches the PCI configuration ports.
pub unsafe fn enumerate_bus0() -> alloc::vec::Vec<(Bdf, u16, u16)> {
    // SAFETY: touches only the configuration ports.
    unsafe { virtiopci::enumerate_bus0(&Ports) }
}

/// Bring up one virtio-pci function's transport: enable memory + bus master, walk the vendor
/// capabilities, and map every region this target's rule admits.
///
/// # Safety
/// bdf must name a virtio-modern function.
pub unsafe fn transport_new(bdf: Bdf) -> Result<PciTransport, &'static str> {
    // SAFETY: regions resolve through [Ports], whose map_region applies ADR-037's admission rule.
    unsafe { PciTransport::new(&Ports, bdf) }
}

#[cfg(feature = "input-msix")]
fn cap_ptr(env: &Ports, bdf: Bdf) -> Option<u8> {
    let mut ptr = unsafe { virtiopci::cfg_read8(env, bdf, virtiopci::CFG_CAP_PTR) } & 0xfc;
    let mut hops = 0;
    while ptr != 0 && hops < 48 {
        hops += 1;
        let id = unsafe { virtiopci::cfg_read8(env, bdf, ptr) };
        if id == CAP_ID_MSIX {
            return Some(ptr);
        }
        ptr = unsafe { virtiopci::cfg_read8(env, bdf, ptr + 1) } & 0xfc;
    }
    None
}

#[cfg(feature = "input-msix")]
unsafe fn bar_base(env: &Ports, bdf: Bdf, index: u8) -> Option<u64> {
    if index > 5 {
        return None;
    }
    let lo = unsafe { env.read32(bdf, virtiopci::CFG_BAR0 + index * 4) };
    if lo == 0xffff_ffff || lo & 1 != 0 {
        return None;
    }
    let ty = (lo >> 1) & 0x3;
    if ty == 0x2 {
        if index == 5 {
            return None;
        }
        let hi = unsafe { env.read32(bdf, virtiopci::CFG_BAR0 + (index + 1) * 4) };
        Some(((hi as u64) << 32) | (lo as u64 & 0xffff_fff0))
    } else {
        Some((lo as u64) & 0xffff_fff0)
    }
}

/// Program one MSI-X table entry to deliver to the BSP LAPIC and return the table/vector pair
/// that was actually selected.  The device stays masked until the complete message is visible,
/// then MSI-X is enabled and legacy INTx is disabled.  No guessed BAR or capability offset is
/// accepted: a missing/cyclic capability list, I/O BAR, short table, or unmappable table refuses.
///
/// The vector is allocated by the kernel's fixed interrupt domain (0x51 for the input wake path),
/// while the MSI-X table index is independently validated against the device-advertised size.
#[cfg(feature = "input-msix")]
pub unsafe fn enable_msix(bdf: Bdf, vector: u8) -> Result<usize, &'static str> {
    let env = Ports;
    let cap = cap_ptr(&env, bdf).ok_or("PCI function has no MSI-X capability")?;
    let ctrl = unsafe { virtiopci::cfg_read16(&env, bdf, cap + MSIX_FLAGS) };
    let count = ((ctrl & 0x07ff) as usize) + 1;
    if count == 0 {
        return Err("MSI-X advertises an empty table");
    }
    let table = unsafe { env.read32(bdf, cap + MSIX_TABLE) };
    let bir = (table & 0x7) as u8;
    let offset = (table & 0xffff_fff8) as u64;
    let bar = unsafe { bar_base(&env, bdf, bir) }.ok_or("MSI-X table names an invalid BAR")?;
    let table_bytes = count.checked_mul(16).ok_or("MSI-X table size overflow")?;
    if offset > u64::MAX - table_bytes as u64 {
        return Err("MSI-X table address overflow");
    }
    let pa = bar.checked_add(offset).ok_or("MSI-X table base overflow")?;
    if pa > usize::MAX as u64 {
        return Err("MSI-X table is outside the target address space");
    }
    if !vm::map_device_range(pa as usize, table_bytes) {
        return Err("MSI-X table could not be admitted as device memory");
    }

    // Mask the function before touching its table entry. The per-vector mask is then also kept
    // set until all four DWORDs have been written, avoiding a partially programmed message.
    let mut flags = ctrl | MSIX_FUNCTION_MASK;
    let cap_word = unsafe { env.read32(bdf, cap) };
    let cap_word = (cap_word & 0xffff) | ((flags as u32) << 16);
    unsafe { env.write32(bdf, cap, cap_word) };
    let entry = pa as usize;
    unsafe {
        core::ptr::write_volatile(entry as *mut u32, 0xfee0_0000);
        core::ptr::write_volatile((entry + 4) as *mut u32, 0);
        core::ptr::write_volatile((entry + 8) as *mut u32, vector as u32);
        core::ptr::write_volatile((entry + 12) as *mut u32, 0);
    }

    // Message delivery is now authoritative; prevent the legacy pin from generating a second
    // interrupt path for the same device.
    let command_status = unsafe { env.read32(bdf, virtiopci::CFG_COMMAND) };
    let command = (command_status & 0xffff) | PCI_COMMAND_INTX_DISABLE;
    // Config-space status contains RW1C bits; writing the previously read status value back here
    // could acknowledge unrelated device faults. Preserve only the command half and write zeroes
    // into the status half instead.
    unsafe { env.write32(bdf, virtiopci::CFG_COMMAND, command) };

    flags |= MSIX_ENABLE;
    flags &= !MSIX_FUNCTION_MASK;
    let cap_word = unsafe { env.read32(bdf, cap) };
    let cap_word = (cap_word & 0xffff) | ((flags as u32) << 16);
    unsafe { env.write32(bdf, cap, cap_word) };
    Ok(count)
}

/// This target's NVMe driver (ADR-223): the shared driver over firmware-assigned BAR0.
pub type Nvme = kernel_core::nvme::Nvme<crate::virtio::X86Virtio, kernel_core::nvme::MmioRegs>;

/// Blocks on the NVMe image the VM gate attaches (1 MiB).
const NVME_GATE_BLOCKS: usize = 256;

/// Prove the shared NVMe driver against the first NVM Express function on bus 0 (found by class
/// code, any vendor). `Ok(0)` = none attached. Firmware (UEFI) already assigned the BARs here.
pub fn nvme_selftest() -> Result<u32, (u32, &'static str)> {
    // SAFETY: touches only configuration ports, then BAR0 of the function found.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&Ports, virtiopci::CLASS_NVME, 0) }) else {
        kprintln!("[nvme] no controller (skipped)");
        return Ok(0);
    };
    let opened = (|| {
        // SAFETY: this boot owns the function; decoding + bus master on, BAR0 mapped as device memory.
        unsafe { virtiopci::enable_bus_master(&Ports, bdf) };
        let pa = virtiopci::bar_base_pa(&Ports, bdf, 0)?;
        let base = Ports
            .map_region(pa, 0x2000)
            .ok_or("nvme BAR0 could not be mapped as device memory")?;
        // The I/O completion queue interrupts on its own MSI-X entry (ADR-264). A function that
        // cannot deliver one (no MSI-X, an x2APIC-mode LAPIC) is not a failed boot (ADR-228):
        // the queue is created polled and the reason is carried to the boot log.
        let armed = unsafe { crate::devirq::arm_nvme(bdf) };
        let (entry, reason) = match armed {
            Ok(entry) => (Some(entry), None),
            Err(why) => (None, Some(why)),
        };
        unsafe { Nvme::init_with_io_vector(kernel_core::nvme::MmioRegs::new(base), entry) }
            .map(|(dev, rep)| (dev, rep, reason))
    })();
    let (mut dev, rep, fallback) = match opened {
        Ok(t) => t,
        Err(e) => {
            kprintln!("[nvme] init refused: {}", e);
            return Err((0, "nvme controller initialization"));
        }
    };
    kernel_core::nvme::log_report(&rep, bdf.bus, bdf.device, bdf.function, &mut |s| {
        kprintln!("{}", s)
    });
    // A namespace that holds a model makes this machine an inference engine (ADR-275). Asked HERE,
    // before the suite below, which expects its own scratch image.
    kernel_core::appliance::enter_if_model::<crate::hal::Amd64Hal>(
        &dev,
        crate::serial::getc,
        crate::serial::putc,
        crate::heap::used_bytes,
        crate::heap::grow,
        &crate::smp::CREW,
        &mut crate::netstatic::ModelDoor,
    );
    let mut log = |n: usize, passed: bool, name: &str| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    };
    // The polled invariants first, unchanged: they prove the driver itself.
    let polled = match kernel_core::nvme::device_suite(&mut dev, NVME_GATE_BLOCKS, &mut log) {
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
            crate::devirq::with_interrupts(|| {
                kernel_core::nvme::interrupt_suite(
                    &dev,
                    polled,
                    &crate::devirq::probe_nvme,
                    &mut log,
                )
            })
            .inspect(|_| {
                kernel_core::devirq::completion_line(
                    "nvme",
                    &alloc::format!(
                        "MSI-X vector {:#x}, table entry {}",
                        crate::idt::NVME_MSIX_VECTOR,
                        dev.io_vector().unwrap_or(0)
                    ),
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
            kernel_core::nvme::fallback_suite(&dev, polled, reason, &mut log)
        }
    };
    match verdict {
        Ok(n) => Ok((polled + n) as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// This target's e1000 driver (ADR-224) over firmware-assigned BAR0.
pub type E1000 = kernel_core::e1000::E1000<crate::virtio::X86Virtio, kernel_core::e1000::MmioRegs>;

/// Prove the shared e1000 driver against the first Intel 8254x on bus 0. `Ok(0)` = none attached.
/// The e1000 function this boot drives, if any (ADR-235: the VT-d suite maps its grants).
///
/// # Safety
/// Touches only PCI configuration ports.
pub unsafe fn find_e1000() -> Option<Bdf> {
    use kernel_core::e1000;
    unsafe { virtiopci::enumerate_bus0(&Ports) }
        .into_iter()
        .find(|&(_, v, d)| v == e1000::VENDOR_INTEL && e1000::DEVICE_IDS.contains(&d))
        .map(|(bdf, _, _)| bdf)
}

/// The device is handed back when its suite holds, so the console can keep it (ADR-235).
pub fn e1000_selftest() -> Result<(u32, Option<E1000>), (u32, &'static str)> {
    intel_nic_selftest(&kernel_core::e1000::DEVICE_IDS, "e1000")
}

/// The same driver over an 82574L (QEMU `e1000e`, ADR-254). The device is dropped (quiesced) after
/// its suite. `Ok(0)` = none attached.
pub fn e1000e_selftest() -> Result<u32, (u32, &'static str)> {
    intel_nic_selftest(&kernel_core::e1000::DEVICE_IDS_82574, "e1000e").map(|(n, _)| n)
}

fn intel_nic_selftest(ids: &[u16], tag: &str) -> Result<(u32, Option<E1000>), (u32, &'static str)> {
    use kernel_core::e1000;
    // SAFETY: touches only configuration ports.
    let found = unsafe { virtiopci::enumerate_bus0(&Ports) }
        .into_iter()
        .find(|&(_, v, d)| v == e1000::VENDOR_INTEL && ids.contains(&d));
    let Some((bdf, _, dev_id)) = found else {
        kprintln!("[{}] no controller (skipped)", tag);
        return Ok((0, None));
    };
    let opened = (|| {
        // SAFETY: this boot owns the function; decoding + bus master on, BAR0 mapped as device memory.
        unsafe { virtiopci::enable_bus_master(&Ports, bdf) };
        let pa = virtiopci::bar_base_pa(&Ports, bdf, 0)?;
        let base = Ports
            .map_region(pa, 0x6000)
            .ok_or("e1000 BAR0 could not be mapped as device memory")?;
        unsafe { E1000::init(e1000::MmioRegs::new(base)) }
    })();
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
        tag, bdf.bus, bdf.device, bdf.function, dev_id, m[0], m[1], m[2], m[3], m[4], m[5]
    );
    match e1000::device_suite(&dev, &mut |n, passed, name| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    }) {
        Ok(n) => Ok((n as u32, Some(dev))),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// Mass storage / SATA / AHCI 1.0 (PCI class 01h, subclass 06h, programming interface 01h).
const CLASS_AHCI: u32 = 0x01_06_01;
/// Blocks on the scratch SATA image the VM gate attaches (1 MiB).
const AHCI_SCRATCH_BLOCKS: usize = 256;

/// Prove the shared AHCI driver against the first AHCI controller (ADR-225). Writes go ONLY to the
/// disk whose serial is `ALETHEIA-SCRATCH`; the boot disk is read. `Ok(0)` = no controller.
pub fn ahci_selftest() -> Result<u32, (u32, &'static str)> {
    use kernel_core::ahci;
    // SAFETY: touches only configuration ports.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&Ports, CLASS_AHCI, 0) }) else {
        kprintln!("[ahci] no controller (skipped)");
        return Ok(0);
    };
    let opened = (|| {
        // SAFETY: this boot owns the function now (firmware handed it over at ExitBootServices).
        unsafe { virtiopci::enable_bus_master(&Ports, bdf) };
        let pa = virtiopci::bar_base_pa(&Ports, bdf, 5)?;
        let base = Ports
            .map_region(pa, 0x1100)
            .ok_or("AHCI ABAR could not be mapped as device memory")?;
        // SAFETY: base is the mapped ABAR.
        let regs = unsafe { ahci::MmioRegs::new(base) };
        let mut disks = alloc::vec::Vec::new();
        for p in ahci::disk_ports(&regs) {
            let d = match unsafe { ahci::AhciDisk::<crate::virtio::X86Virtio, _>::open(regs, p) } {
                Err(ahci::NOT_ATA) => continue, // a CD-ROM or other non-disk port
                r => r?,
            };
            kprintln!(
                "[ahci] port {} serial \"{}\" model \"{}\" {} x {} B{}",
                p,
                core::str::from_utf8(d.serial()).unwrap_or("?").trim(),
                core::str::from_utf8(d.model()).unwrap_or("?").trim(),
                d.sectors(),
                d.sector_bytes(),
                if d.is_scratch() { " (scratch)" } else { "" }
            );
            disks.push(d);
        }
        Ok::<_, &'static str>(disks)
    })();
    let mut disks = match opened {
        Ok(d) => d,
        Err(e) => {
            kprintln!("[ahci] init refused: {}", e);
            return Err((0, "ahci controller initialization"));
        }
    };
    kprintln!(
        "[ahci] controller @ PCI {:02x}:{:02x}.{}",
        bdf.bus,
        bdf.device,
        bdf.function
    );
    let mut log = |n: usize, passed: bool, name: &str| {
        if passed {
            kprintln!("  [pass {:>2}] {}", n, name);
        } else {
            kprintln!("  [FAIL {:>2}] {}", n, name);
        }
    };
    // A disk that holds a model makes this machine an inference engine (ADR-275). Every disk is
    // asked, because the boot disk is one of them and the model is on another.
    for disk in &disks {
        kernel_core::appliance::enter_if_model::<crate::hal::Amd64Hal>(
            disk,
            crate::serial::getc,
            crate::serial::putc,
            crate::heap::used_bytes,
            crate::heap::grow,
            &crate::smp::CREW,
            &mut crate::netstatic::ModelDoor,
        );
    }
    // The polled invariants first, unchanged: they prove the driver itself.
    let polled = match ahci::device_suite(&mut disks, AHCI_SCRATCH_BLOCKS, &mut log) {
        Ok(n) => n,
        Err((i, name)) => return Err((i as u32, name)),
    };
    // Run reads timed on this machine, polled, before any wait is armed (ADR-297). Never gated.
    ahci::log_read_times(&disks, &mut |l| kprintln!("{}", l));
    // Then completions wake the CPU, or, where the function has no MSI (VirtualBox's default
    // chipset), a polled fallback that is named, counted and printed, never silent (ADR-264).
    // SAFETY: this boot owns the function and no command is in flight.
    let armed = unsafe { crate::devirq::arm_ahci(bdf) };
    let verdict = match armed {
        Ok(()) => {
            let mut waits = Ok(());
            for d in disks.iter_mut() {
                d.enable_interrupts();
                waits = waits.and(d.set_completion_wait(Some(crate::devirq::wait_ahci)));
            }
            match waits {
                Ok(()) => crate::devirq::with_interrupts(|| {
                    ahci::interrupt_suite(&disks, polled, &crate::devirq::probe_ahci, &mut log)
                })
                .inspect(|_| {
                    kernel_core::devirq::completion_line(
                        "ahci",
                        &alloc::format!("MSI vector {:#x}", crate::idt::AHCI_MSI_VECTOR),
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
            ahci::fallback_suite(&disks, polled, reason, &mut log)
        }
    };
    match verdict {
        Ok(n) => Ok((polled + n) as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}

/// Prove the shared xHCI driver against the first xHCI controller (ADR-253): bring-up, one USB
/// boot keyboard enumerated and configured, then the controller halted. `Ok(0)` = no controller,
/// or nothing connected to it.
pub fn xhci_selftest() -> Result<u32, (u32, &'static str)> {
    use kernel_core::xhci;
    // SAFETY: touches only config ports.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&Ports, xhci::CLASS_XHCI, 0) }) else {
        kprintln!("[xhci] no controller (skipped)");
        return Ok(0);
    };
    // SAFETY: boot owns the function now (firmware handed it over at ExitBootServices).
    unsafe { virtiopci::enable_bus_master(&Ports, bdf) };
    let Some(base) = virtiopci::bar_base_pa(&Ports, bdf, 0)
        .ok()
        .and_then(|pa| Ports.map_region(pa, xhci::MAP_LEN))
    else {
        return Err((0, "xhci BAR0 could not be mapped as device memory"));
    };
    kprintln!(
        "[xhci] controller @ PCI {:02x}:{:02x}.{}",
        bdf.bus,
        bdf.device,
        bdf.function
    );
    // SAFETY: `base` is the mapped BAR0, MAP_LEN bytes; frames come from this kernel's allocator.
    let r = unsafe {
        xhci::device_suite::<crate::virtio::X86Virtio, _, _>(
            kernel_core::nvme::MmioRegs::new(base),
            xhci::MAP_LEN,
            &mut |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            },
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
/// its first boot keyboard if one is there (ADR-255, ADR-290). `None` = no controller, or one that
/// did not come up (printed).
#[cfg(feature = "interactive")]
pub fn xhci_keep() -> Option<(
    Bdf,
    kernel_core::xhci::KeyboardInput<crate::virtio::X86Virtio, kernel_core::nvme::MmioRegs>,
)> {
    use kernel_core::xhci;
    // SAFETY: touches only config ports.
    let bdf = unsafe { virtiopci::find_class_nth(&Ports, xhci::CLASS_XHCI, 0) }?;
    let pa = virtiopci::bar_base_pa(&Ports, bdf, 0).ok()?;
    let base = Ports.map_region(pa, xhci::MAP_LEN)?;
    // SAFETY: `base` is the mapped BAR0 (bus master already on from the suite); frames come from
    // this kernel's allocator and are never freed while the controller holds them.
    let up = unsafe {
        xhci::Xhci::<crate::virtio::X86Virtio, _>::init(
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
    Some((bdf, xhci::KeyboardInput::new(x, kb)))
}

/// Prove the shared HD Audio driver against the first HDA controller (ADR-258): reset, codec walk,
/// a tone played on the first output stream, then the controller held in reset. `Ok(0)` = no
/// controller, no codec, or no output path.
pub fn hda_selftest() -> Result<u32, (u32, &'static str)> {
    use kernel_core::hda;
    // SAFETY: touches only config ports.
    let Some(bdf) = (unsafe { virtiopci::find_class_nth(&Ports, hda::CLASS_HDA, 0) }) else {
        kprintln!("[hda] no controller (skipped)");
        return Ok(0);
    };
    // SAFETY: boot owns the function now (firmware handed it over at ExitBootServices).
    unsafe { virtiopci::enable_bus_master(&Ports, bdf) };
    let Some(base) = virtiopci::bar_base_pa(&Ports, bdf, 0)
        .ok()
        .and_then(|pa| Ports.map_region(pa, hda::MAP_LEN))
    else {
        return Err((0, "hda BAR0 could not be mapped as device memory"));
    };
    kprintln!(
        "[hda] controller @ PCI {:02x}:{:02x}.{}",
        bdf.bus,
        bdf.device,
        bdf.function
    );
    // SAFETY: `base` is the mapped BAR0, MAP_LEN bytes; frames come from this kernel's allocator.
    let r = unsafe {
        hda::device_suite::<crate::virtio::X86Virtio, _, _>(
            hda::MmioRegs::new(base),
            hda::MAP_LEN,
            &mut |n, passed, name| {
                if passed {
                    kprintln!("  [pass {:>2}] {}", n, name);
                } else {
                    kprintln!("  [FAIL {:>2}] {}", n, name);
                }
            },
            &mut hda_report,
        )
    };
    match r {
        Ok(0) => Ok(0),
        Ok(n) => Ok(n as u32),
        Err((i, name)) => Err((i as u32, name)),
    }
}

fn hda_report(
    rep: &kernel_core::hda::HdaReport,
    path: Option<&kernel_core::hda::OutputPath>,
    buffers: u32,
) {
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
}
