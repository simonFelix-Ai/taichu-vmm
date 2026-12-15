// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Host hardware parameters. Guest devices retain the virtual machine's layout.

#[cfg(feature = "dual-os")]
use taichu_arch::boot::CPU_AFFINITY_SHIFT;
use taichu_arch::gicv3::{gicr, GicV3Driver};
use taichu_arch::PhysAddr;

pub const UART_BASE: u64 = if cfg!(feature = "rk3588") {
    0xfeb5_0000
} else {
    0x0900_0000
};

#[cfg(feature = "dual-os")]
pub const UART_IRQ: u32 = if cfg!(feature = "rk3588") { 365 } else { 33 };

pub const MMIO_BASE: u64 = if cfg!(feature = "rk3588") {
    0xfe00_0000
} else {
    0x0800_0000
};
pub const MMIO_SIZE: u64 = if cfg!(feature = "rk3588") {
    0x0100_0000
} else {
    0x0400_0000
};

#[cfg(feature = "rk3588-qual")]
pub const CAN_BASE: u64 = 0xfea6_0000;
#[cfg(feature = "rk3588-qual")]
pub const CAN_IRQ: taichu_arch::IrqId = taichu_arch::IrqId::new(374);
#[cfg(feature = "rk3588-qual")]
pub const CRU_BASE: u64 = 0xfd7c_0000;

#[cfg(feature = "rk3588")]
pub fn report_mpam(cpu: usize) {
    let pfr0: u64;
    let pfr1: u64;
    // SAFETY: Feature ID registers are read-only and available in EL2.
    unsafe {
        core::arch::asm!(
            "mrs {pfr0}, id_aa64pfr0_el1", "mrs {pfr1}, id_aa64pfr1_el1",
            pfr0 = out(reg) pfr0, pfr1 = out(reg) pfr1, options(nostack, nomem),
        );
    }
    crate::kprintln!(
        "[TAICHU-EL2] pCPU {cpu} MPAM major={} minor={}",
        (pfr0 >> 40) & 0xf, (pfr1 >> 16) & 0xf,
    );
}

#[cfg(feature = "rk3588-qual")]
pub fn prepare_can(cpu: usize) {
    // Keep the firmware's CAN clock divider and pinmux. Enable the two CAN1
    // gates and reset the core and APB together, as the Rockchip driver does.
    const CAN1_BITS: u32 = (1 << 10) | (1 << 11);
    let reset = (CRU_BASE + 0xa2c) as *mut u32;
    // SAFETY: EL2 is the only owner of these CAN1-specific CRU bits and CAN1.
    unsafe {
        ((CRU_BASE + 0x82c) as *mut u32).write_volatile(CAN1_BITS << 16);
        reset.write_volatile((CAN1_BITS << 16) | CAN1_BITS);
        taichu_arch::sysreg::dsb_sy();
        let ticks = taichu_arch::timer::read_cntfrq_hz().div_ceil(500_000);
        let begin = taichu_arch::timer::read_cntpct();
        while taichu_arch::timer::read_cntpct() - begin < ticks {
            core::hint::spin_loop();
        }
        reset.write_volatile(CAN1_BITS << 16);
        taichu_arch::sysreg::dsb_sy();
        quiesce_can(cpu);
        let gic = gic();
        gic.set_trigger_mode(cpu, CAN_IRQ, taichu_arch::gicv3::TriggerMode::Level);
        gic.set_spi_route(CAN_IRQ, cpu_affinity(cpu));
        gic.enable_irq(cpu, CAN_IRQ);
    }
}

#[cfg(feature = "rk3588-qual")]
pub unsafe fn quiesce_can(cpu: usize) {
    // SAFETY: CAN1 is mapped by EL2. Stop this controller before releasing its slot.
    unsafe {
        gic().disable_irq(cpu, CAN_IRQ);
        ((CAN_BASE + 0x10) as *mut u32).write_volatile(0x7fff);
        (CAN_BASE as *mut u32).write_volatile(0);
        ((CAN_BASE + 0x0c) as *mut u32).write_volatile(0x7fff);
    }
}

pub fn gic() -> GicV3Driver {
    let (dist, redist) = if cfg!(feature = "rk3588") {
        (0xfe60_0000, 0xfe68_0000)
    } else {
        (0x0800_0000, 0x080a_0000)
    };
    GicV3Driver::new(PhysAddr::new(dist), PhysAddr::new(redist), gicr::STRIDE_V3)
}

#[cfg(feature = "dual-os")]
pub fn cpu_index(mpidr: u64) -> usize {
    ((mpidr >> CPU_AFFINITY_SHIFT) & 0xff) as usize
}

#[cfg(feature = "dual-os")]
pub fn cpu_affinity(index: usize) -> u64 {
    (index as u64) << CPU_AFFINITY_SHIFT
}

/// Emits a short UART marker before the shared console lock is safe to acquire.
#[cfg(all(feature = "rk3588", feature = "dual-os"))]
pub fn early_secondary_marker(cpu: usize) {
    let lsr = (UART_BASE + 0x14) as *const u32;
    let thr = UART_BASE as *mut u32;
    for byte in [b'<', b'0' + cpu as u8, b'>'] {
        // SAFETY: UART2 is initialized by firmware and accessed by physical address here.
        unsafe {
            for _ in 0..10_000 {
                if lsr.read_volatile() & (1 << 5) != 0 {
                    thr.write_volatile(u32::from(byte));
                    break;
                }
            }
        }
    }
}

/// Sets the non-VHE CPTR_EL2 defaults for the Cortex-A55/A76 cores after firmware handoff.
#[cfg(feature = "rk3588")]
pub fn init_el2_cpu() {
    const CPTR_EL2_RES1: u64 = 0x33ff;
    // SAFETY: Running at EL2 with E2H clear. Allow FP/ASIMD as required by the guests.
    unsafe {
        core::arch::asm!(
            "msr cptr_el2, {value}",
            "isb",
            value = in(reg) CPTR_EL2_RES1,
            options(nostack, nomem),
        );
    }
}

#[cfg(all(feature = "rk3588", not(feature = "dual-os")))]
pub fn reset_after_smoke_test() {
    // SAFETY: UART2 is mapped as Device memory. Wait for the last diagnostic byte to shift out.
    unsafe {
        let lsr = (UART_BASE + 0x14) as *const u32;
        while lsr.read_volatile() & (1 << 6) == 0 {
            core::hint::spin_loop();
        }
        let _ = taichu_arch::sysreg::smc_call(0x8400_0009, 0, 0, 0);
    }
}

/// Enables an identity map before the console or heap takes its first spinlock.
///
/// # Safety
/// The primary CPU must have cleared BSS, be running at EL2 with the MMU off,
/// and use a stack in the identity-mapped VMM range.
#[cfg(feature = "rk3588")]
pub unsafe fn enable_bootstrap_mmu() {
    use core::ptr::{addr_of, addr_of_mut};
    use taichu_arch::mmu::Stage1Attr;
    use taichu_arch::sysreg::{
        isb, mair_el2, physical_address_size, sctlr_el2, tcr_el2, tlbi_alle2is,
        write_mair_el2, write_sctlr_el2, write_tcr_el2, write_ttbr0_el2,
    };

    #[repr(C, align(4096))]
    struct Table([u64; 512]);

    static mut ROOT: Table = Table([0; 512]);
    static BLOCKS: Table = {
        let mut entries = [0; 512];
        entries[1] = Stage1Attr::NORMAL_RWX.encode_leaf(PhysAddr::new(0x4000_0000), false);
        entries[3] = Stage1Attr::DEVICE_RW.encode_leaf(PhysAddr::new(0xc000_0000), false);
        Table(entries)
    };

    let root = addr_of_mut!(ROOT);
    let blocks = addr_of!(BLOCKS) as u64;
    // SAFETY: Boot is single-threaded and both tables are page-aligned in VMM RAM.
    unsafe {
        root.cast::<u64>().write_volatile(blocks | 0b11);
        write_mair_el2(mair_el2::DEFAULT);
        write_tcr_el2(tcr_el2::build_4k(48, physical_address_size()));
        write_ttbr0_el2(root as u64);
        tlbi_alle2is();
        write_sctlr_el2(sctlr_el2::ENABLED_MMU_CACHES);
        isb();
    }
}

// U-Boot booti uses the arm64 Image header and passes the DTB in x0.
// Flags specify a 4 KiB page size and allow any aligned placement in DRAM.
#[cfg(feature = "rk3588")]
core::arch::global_asm!(
    r#"
    .section .text.image_header, "ax"
    b _start
    nop
    .quad 0
    .quad __kernel_image_size
    .quad 0xa
    .quad 0, 0, 0
    .long 0x644d5241
    .long 0
    "#
);
