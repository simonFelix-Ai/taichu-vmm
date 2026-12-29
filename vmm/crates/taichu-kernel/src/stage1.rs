// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! One immutable EL2 identity map, built before the first heap or console lock.

use core::ptr::{addr_of, addr_of_mut};
use taichu_arch::mmu::{
    FrameAllocator, MmuError, PageTable, Stage1Attr, Stage1PageTable, TableLevels,
};
use taichu_arch::sysreg::{
    self, hcr_el2, isb, mair_el2, physical_address_size, sctlr_el2, tcr_el2,
};
use taichu_arch::{PhysAddr, VirtAddr, PAGE_SIZE};

use crate::platform;

pub const RAM_START: u64 = taichu_config::boot::EL2_RAM_START;
pub const RAM_END: u64 = crate::profile::PROFILE.el2_ram_end();

extern "C" {
    static __text_start: u8;
    static __rodata_start: u8;
    static __data_start: u8;
}

// L0 + L1, RAM and MMIO L2s, up to two unaligned section ends and the CRU L3.
// The BSP clears these frames in BSS before entering Rust. They stay reserved
// for the lifetime of the kernel, separate from the guest page-table allocator.
static mut TABLES: [PageTable; 8] = [const { PageTable::new() }; 8];

struct BootFrames<'a> {
    pages: &'a mut [PageTable; 8],
    used: u8,
}

impl BootFrames<'_> {
    fn index(&self, pa: PhysAddr) -> usize {
        (pa.as_u64() as usize - self.pages.as_ptr() as usize) / PAGE_SIZE
    }
}

impl FrameAllocator for BootFrames<'_> {
    fn alloc_frame(&mut self) -> Option<PhysAddr> {
        let index = self.used.trailing_ones() as usize;
        let page = self.pages.get_mut(index)?;
        self.used |= 1 << index;
        page.clear();
        Some(PhysAddr::new(page as *mut PageTable as u64))
    }

    unsafe fn dealloc_frame(&mut self, pa: PhysAddr) {
        self.used &= !(1 << self.index(pa));
    }

    fn table_ref(&self, pa: PhysAddr) -> &PageTable {
        &self.pages[self.index(pa)]
    }

    fn table_mut(&mut self, pa: PhysAddr) -> &mut PageTable {
        let index = self.index(pa);
        &mut self.pages[index]
    }
}

fn build(frames: &mut BootFrames<'_>) -> Result<Stage1PageTable, MmuError> {
    let text = addr_of!(__text_start) as u64;
    let rodata = addr_of!(__rodata_start) as u64;
    let data = addr_of!(__data_start) as u64;
    let mut table = Stage1PageTable::try_new(TableLevels::Level4_48Bit, frames)?;
    // The image header, reset stubs and vectors belong to .text. Keep the
    // independently exported .taichu_boot_config read-only together with .rodata.
    for (start, end, attr) in [
        (RAM_START, text, Stage1Attr::NORMAL_RW),
        (text, rodata, Stage1Attr::NORMAL_RX),
        (rodata, data, Stage1Attr::NORMAL_RO),
        (data, RAM_END, Stage1Attr::NORMAL_RW),
        (
            platform::MMIO_BASE,
            platform::MMIO_BASE + platform::MMIO_SIZE,
            Stage1Attr::DEVICE_RW,
        ),
        #[cfg(feature = "rk3588-qual")]
        (
            platform::CRU_BASE,
            platform::CRU_BASE + PAGE_SIZE as u64,
            Stage1Attr::DEVICE_RW,
        ),
    ] {
        table.map_region(
            VirtAddr::new(start),
            PhysAddr::new(start),
            end - start,
            attr,
            frames,
        )?;
        // Check both sides of permission transitions before enabling the MMU.
        for va in [start, end - 1] {
            if table.translate(VirtAddr::new(va), frames) != Some((PhysAddr::new(va), attr)) {
                return Err(MmuError::NotMapped);
            }
        }
    }
    Ok(table)
}

/// # Safety
/// Called once on the primary at EL2 after BSS clearing, with the MMU off and
/// all secondaries parked. Building the tables must not allocate or take a lock.
pub unsafe fn enable_primary() -> usize {
    // SAFETY: Only this CPU accesses the BSS pool until the table is complete.
    let pages = unsafe { &mut *addr_of_mut!(TABLES) };
    let mut frames = BootFrames { pages, used: 0 };
    let Ok(table) = build(&mut frames) else {
        // The console lock is not usable before RAM has Normal memory attributes.
        crate::halt_forever();
    };
    let used = frames.used.count_ones() as usize;
    if table.root_pa().as_u64() != addr_of!(TABLES) as u64 {
        crate::halt_forever();
    }
    sysreg::dsb_sy();
    // SAFETY: The complete map covers the current PC, stack, all tables and MMIO.
    unsafe { install(table.root_pa().as_u64(), true) };
    used
}

/// # Safety
/// Entered by a secondary at EL2 with MMU off after the primary published the tables.
#[cfg(feature = "dual-os")]
pub unsafe fn enable_secondary() {
    // The first allocation in the zeroed pool is always the root. Its physical
    // address is link-time constant and needs no pre-MMU atomic mailbox access.
    // SAFETY: The primary has completed all writes before starting this CPU.
    unsafe { install(addr_of!(TABLES) as u64, false) };
}

unsafe fn install(root: u64, primary: bool) {
    let tcr = tcr_el2::build_4k(
        TableLevels::Level4_48Bit.address_bits(),
        physical_address_size().without_lpa2(),
    );
    // SAFETY: The calling CPU is at EL2 with interrupts masked and a complete
    // identity map. Select non-VHE EL2 before interpreting TCR and SCTLR fields.
    unsafe {
        sysreg::write_hcr_el2(hcr_el2::RW);
        isb();
        sysreg::write_mair_el2(mair_el2::DEFAULT);
        sysreg::write_tcr_el2(tcr);
        sysreg::write_ttbr0_el2(root);
        isb();
        if primary {
            sysreg::tlbi_alle2is();
        } else {
            sysreg::tlbi_alle2();
        }
        sysreg::write_sctlr_el2(sctlr_el2::ENABLED_MMU_CACHES | sctlr_el2::WXN);
        isb();
    }
    let required = sctlr_el2::M | sctlr_el2::WXN;
    if sysreg::read_ttbr0_el2() != root || sysreg::read_sctlr_el2() & required != required {
        crate::halt_forever();
    }
}
