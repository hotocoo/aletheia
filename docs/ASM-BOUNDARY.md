# The assembly/Rust boundary (ALET-P3-001, ADR-069 wave)

Every place Rust hands control to the machine — inline `asm!`, `naked_asm!` or
`global_asm!` — is the part of a kernel a reader cannot reason about from the types alone.
This page is the CENTRALIZED inventory of those places: one row per file, what its assembly is
FOR, and how many sites it holds. `scripts/check-boundary-docs.sh` regenerates the inventory
from the tree and fails when this page drifts in either direction (a new undocumented site, or a
row describing code that no longer exists).

**Counting rule (stated because it is enforced):** a SITE is any line of a `.rs` file under
`kernel/src`, `kernel-core/src`, `kernel-x86_64/src` or `kernel-riscv64/src` whose first
non-whitespace character is not `//` and which contains the token `asm!`, `naked_asm!` or
`global_asm!`. Purely-prose comment lines are excluded; trailing comments on code lines count,
because they sit on code.

## Why each boundary exists

The sites fall into five families, and every family has the same shape of justification: there
is no instruction encoding for it in Rust, and the compiler cannot be allowed to reorder around
it. **Entry/exit trampolines** (`usermode.rs`, `trap.rs`, `main.rs`, `exit.rs`) move
between privilege levels and save/restore frames whose exact layout the rest of the kernel
depends on. **Address-space control** (`vm.rs`) writes root registers and issues the
shootdown/fence instructions (`tlbi`, `sfence.vma`, `invlpg`) whose ordering against memory
accesses IS the semantics. **Synchronization and CPU lifecycle** (`smp.rs`, `arch.rs`,
`conirq.rs`, `bench.rs`) start secondaries, raise inter-processor interrupts, idle the core
and read cycle counters. **Device access** (`virtio.rs`, `pci.rs`, `hal.rs`,
`shellio.rs`, `semihosting.rs`, `sbi.rs`) performs MMIO with fences, port I/O, SBI calls
and semihosting traps that have no portable Rust spelling. Nothing else uses assembly: policy,
data structures, drivers' logic and all protocol code are plain safe-or-reviewed Rust.

## Inventory

| File | Sites | What the assembly is for |
|------|-------|--------------------------|
| `kernel/src/arch.rs` | 3 | aarch64 system-register read/write, fence + wfe/sev, counter reads |
| `kernel/src/bench.rs` | 4 | cycle-counter and barrier instructions for the boot benchmark family |
| `kernel/src/conirq.rs` | 9 | GIC interrupt acknowledge/EOI sequencing for the console input path, plus the generic-timer PPI the live desktop is pumped from (ADR-085): CNTFRQ read, CNTP_TVAL/CNTP_CTL arm; the console idle's `wfi`, issued with IRQs masked after the ring is checked empty (ADR-180); and the block completion wait's `wfi` plus the timer disarm that ends its one-shot (ADR-261) |
| `kernel/src/devirq.rs` | 8 | the NVMe and AHCI completion wait (ADR-264): `daif` read and set/clear of the IRQ mask, CNTP_TVAL/CNTP_CTL arm, read and disarm of the bounding one-shot, and the `wfi` issued with IRQs masked after the completion was checked absent |
| `kernel/src/smmu.rs` | 1 | `dsb sy` in `MmioRegs::publish_barrier`, before every SMMU register write that tells the unit to read tables or queues the kernel just wrote (ADR-270) |
| `kernel/src/main.rs` | 2 | entry hand-off from the `_start` stub; boot stack/exception-level setup |
| `kernel/src/semihosting.rs` | 2 | ARM semihosting call sequence (HLT instruction) |
| `kernel/src/shellio.rs` | 1 | the PSCI `SYSTEM_RESET` call behind `reboot` (the idle's `wfi` moved to `conirq.rs`, ADR-180) |
| `kernel/src/smp.rs` | 8 | secondary-CPU startup trampoline, PSCI CPU_ON conduit, IPI dispatch, the crew's barrier and WFI (ADR-283, ADR-285) |
| `kernel/src/usermode.rs` | 12 | EL0 transition eret frames, syscall entry/return, context switch; the `wfi` a blocking run waits for a sleeping program with (ADR-287); `msr cpacr_el1` and `fmov d0` of the ADR-325 canary; the ADR-330 register probe programs, as one `global_asm` block |
| `kernel/src/virtio.rs` | 1 | MMIO notify write with device-memory fence |
| `kernel/src/vm.rs` | 13 | TTBR0 load, TLBI shootdown variants, DSB/ISB barriers, descriptor walks |
| `kernel/src/heap.rs` | 4 | the `heaptrace` diagnostic feature (ADR-182): one read of x29 to start the frame-record walk, compiled out of gate builds; the freeing heap's interrupt mask (ADR-198): `mrs daif` + `msr daifset, #2` to save-and-mask, `msr daifclr, #2` to restore, so the timer interrupt never spins on a lock its own CPU holds |
| `kernel-riscv64/src/heap.rs` | 2 | the freeing heap's interrupt mask (ADR-198): `csrrci sstatus, 2` to save-and-mask SIE, `csrsi sstatus, 2` to restore |
| `kernel-riscv64/src/arch.rs` | 1 | csrrw/csrr system-register access |
| `kernel-riscv64/src/conirq.rs` | 10 | PLIC claim/complete sequencing for console interrupts, plus the S-mode timer the live desktop is pumped from (ADR-085): the `time` CSR read and the `sie.STIE` enable; the console idle's `wfi`, issued with `sstatus.SIE` clear after the ring is checked empty (ADR-180); and the block completion wait's `time` read, `wfi`, and `sie.STIE` enable for its one-shot (ADR-261) |
| `kernel-riscv64/src/exit.rs` | 1 | QEMU test-finish exit path |
| `kernel-riscv64/src/main.rs` | 1 | entry hand-off from the SBI-booted start stub |
| `kernel-riscv64/src/sbi.rs` | 2 | SBI ecall wrappers (console putchar, system reset) |
| `kernel-riscv64/src/smp.rs` | 8 | secondary hart start via SBI HSM, IPI via CLINT/SSIP, the crew's WFI and its `sie.SSIE` (ADR-283) |
| `kernel-riscv64/src/trap.rs` | 5 | stvec vector stubs, scause/seepage-free save/restore frames |
| `kernel-riscv64/src/usermode.rs` | 25 | U-mode transition sret frames, syscall trampolines; the console's `tasks` run (ADR-199): `csrrw sie, zero` to mask every interrupt source for the run, `csrw sie` to restore it; `SYS_WRITE_CONSOLE` (ADR-204): `csrs sstatus, SUM` so S-mode may read the program's page for exactly the copy, `csrc sstatus, SUM` after; the `wfi` a blocking run waits for a sleeping program with (ADR-287); a slice on any hart in a round (ADR-315): `csrr` of `stvec`/`sie`, `csrw sie` to leave only the slice timer and later both restored, `fence.i` before running code the boot hart wrote; the boot suite reads each hart's `sie`, `stvec` and `sip`; the ADR-325 canary: `csrs sstatus, FS` and `fmv.d.x`; ADR-330: the register probe programs, and the canary `csrw scounteren` |
| `userland/src/sys.rs` | 6 | the program side of the syscall ABI (ADR-205): one trap instruction per CPU (`svc #0`, `ecall`, `int 0x80`) with the number and two arguments in the registers the kernel reads, and the four-argument form for `SYS_FS_READ` and `SYS_FS_WRITE` (ADR-207, ADR-286: x0..x3, a0..a3, rdi/rsi/rdx/r10) |
| `kernel-riscv64/src/virtio.rs` | 1 | MMIO notify write with fence |
| `kernel-riscv64/src/vm.rs` | 6 | satp load, sfence.vma shootdowns, fence.i |
| `kernel-x86_64/src/hal.rs` | 2 | port-mapped I/O (in/out), cli/sti/hlt |
| `kernel-x86_64/src/pci.rs` | 2 | legacy PCI config-space ports 0xCF8/0xCFC |
| `kernel-x86_64/src/rdrand.rs` | 1 | `rdrand` + `setc`: the CPU generator as the TLS entropy source when no virtio-rng exists (ADR-236) |
| `kernel-x86_64/src/hwpm.rs` | 2 | `rdmsr`/`wrmsr` for the architectural HWP performance registers |
| `kernel-x86_64/src/smp.rs` | 3 | INIT-SIPI startup sequence, LAPIC EOI, pause |
| `kernel-x86_64/src/usermode.rs` | 6 | syscall/sysret fast-path and iretq ring-3 frames; the ADR-325 canary: `clts` and `movq` into `xmm0` and `mm0`; ADR-330: the register probe programs, and the `CR4` read and write of `close_ring3_extras` |
| `kernel-x86_64/src/virtio.rs` | 1 | MMIO notify write |
| `kernel-x86_64/src/shellio.rs` | 1 | the block completion wait's `sti; hlt` (ADR-260), issued after IF was cleared and the used ring checked, with a LAPIC one-shot armed so a dead device still wakes the CPU |
| `kernel-x86_64/src/conirq.rs` | 1 | the console idle's `sti; hlt`, issued after IF was cleared and the ring checked empty, so `sti`'s shadow cannot lose the wake-up (ADR-180) |
| `kernel-x86_64/src/devirq.rs` | 1 | the NVMe and AHCI completion wait's `sti; hlt`, issued with IF cleared and the completion checked absent, so `sti`'s shadow cannot lose the wake-up (ADR-264) |

## Rules of the boundary

1. Assembly exists only where an INSTRUCTION has no Rust spelling or reordering would change
   semantics. A patch adding an asm! site for something Rust can express is wrong on sight.
2. Every site carries a comment stating WHAT the sequence does and what ordering it guarantees;
   the frame layouts these stubs build are pinned by const-asserts and register round-trip
   suites (ADR-039) so assembly and Rust cannot disagree silently.
3. This page must match the tree — the checker enforces both directions. Adding a site without
   documenting it here fails CI, and so does deleting code while leaving its row behind.
