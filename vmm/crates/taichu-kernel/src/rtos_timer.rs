// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
//! Dedicated list register for the qualification RTOS's architected timer.

use core::sync::atomic::{AtomicU64, Ordering};

use taichu_arch::gicv3::{
    num_list_registers, read_ich_elrsr_el2, write_icc_dir_el1, write_icc_eoir1_el1, write_ich_lr,
};
use taichu_arch::timer::{ctl, read_cntv_ctl_el0, timer_irq, write_cntv_ctl_el0};
use taichu_arch::vgicv3::VirtualGicV3;
use taichu_arch::{IrqId, VcpuId};

// This template is read and written only on the RTOS's dedicated physical CPU.
const INACTIVE: u64 = 0;
const MASKED: u64 = 1;
static TIMER_LR: AtomicU64 = AtomicU64::new(INACTIVE);

pub fn enable() {
    if num_list_registers() >= 2 {
        TIMER_LR.store(MASKED, Ordering::Relaxed);
    }
}

pub fn disable() {
    TIMER_LR.store(INACTIVE, Ordering::Relaxed);
}

pub fn reserved(cpu: usize) -> bool {
    cpu == crate::lifecycle::FIRST_CPU && TIMER_LR.load(Ordering::Relaxed) != INACTIVE
}

pub fn configure(vgic: &VirtualGicV3) {
    let template = vgic
        .direct_ppi_lr(VcpuId::BSP, timer_irq::EL1_VIRT)
        .map_or(MASKED, |lr| lr.encode());
    TIMER_LR.store(template, Ordering::Relaxed);
}

pub fn deliver(cpu: usize, irq: IrqId) -> bool {
    if cpu != crate::lifecycle::FIRST_CPU || irq != timer_irq::EL1_VIRT {
        return false;
    }
    let template = TIMER_LR.load(Ordering::Relaxed);
    if template == INACTIVE {
        return false;
    }
    let last = num_list_registers() - 1;
    if template != MASKED && read_ich_elrsr_el2() & (1 << last) == 0 {
        // A level-triggered PPI normally cannot reassert while the previous
        // interrupt is still active. Let the generic path handle that case.
        return false;
    }
    // SAFETY: This EL2 CPU has acknowledged its local timer. The reserved LR
    // cannot be overwritten by the distributor's generic LR allocator.
    unsafe {
        if template == MASKED {
            write_cntv_ctl_el0(read_cntv_ctl_el0() | ctl::IMASK);
        } else {
            write_ich_lr(last, template);
        }
        write_icc_eoir1_el1(irq);
        if template == MASKED {
            write_icc_dir_el1(irq);
        }
    }
    true
}
