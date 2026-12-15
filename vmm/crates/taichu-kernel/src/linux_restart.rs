// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial

//! Warm restart for the RK3588 dual-image Linux guest with two exclusive CPUs.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use taichu_arch::context::TrapFrame;
use taichu_arch::gicv3::{
    num_list_registers, write_icc_dir_el1, write_ich_hcr_el2, write_ich_lr, write_ich_vmcr_el2,
};
use taichu_arch::sysreg::{
    clean_data_to_poc, dsb_sy, ic_iallu, isb, tlbi_vmalls12e1, write_hcr_el2, write_vttbr_el2,
};
use taichu_arch::timer::{read_cntfrq_hz, read_cntpct, timer_irq, write_cntv_ctl_el0};
use taichu_arch::{VcpuId, VmId};
use taichu_config::{HyperSystemConfig, VmOsImages};
use taichu_core::VcpuKey;

use crate::{console, install_guest_context, kprintln, lifecycle, send_kick_mask};
use crate::{HYPERVISOR_STATE, PCPU_VM_ID};

pub const BSP: usize = 0;
pub const SECONDARY: usize = 1;
pub const VM: VmId = VmId::new(1);
// Covers the Image, DTB and initrd at their documented load addresses.
const BOOT_START: u64 = 0x5020_0000;
const BOOT_END: u64 = 0x5600_0000;
const SAVED: u64 = 0x4400_0000;
const SHM: u64 = 0x7000_0000;
const SHM_BYTES: usize = 0x0020_0000;
static RESET: AtomicBool = AtomicBool::new(false);
static PARKED: AtomicBool = AtomicBool::new(false);
static START: AtomicBool = AtomicBool::new(false);
static GENERATION: AtomicU64 = AtomicU64::new(0);

// Preserve the snapshot offsets used by the board loader, but never copy the
// unused RAM between the kernel, DTB and initrd reservations.
fn payload_regions(images: &VmOsImages) -> [(u64, usize); 3] {
    [
        (images.kernel_load_pa, images.kernel_size as usize),
        (images.dtb_load_pa, images.dtb_size as usize),
        (images.ramdisk_load_pa, images.ramdisk_size as usize),
    ]
}

pub fn prepare(config: &HyperSystemConfig) -> HyperSystemConfig {
    let vm = &config.vms[0];
    assert!(vm.vcpu_affinity == [BSP as u32, SECONDARY as u32]);
    assert!(vm.os_images.kernel_load_pa == BOOT_START);
    let regions = payload_regions(&vm.os_images);
    let mut end = BOOT_START;
    for (start, size) in regions {
        assert!(start >= end && start < BOOT_END && size > 0);
        assert!(size as u64 <= BOOT_END - start);
        end = start + size as u64;
    }
    let mut linux = config.clone();
    linux.vms.truncate(1);

    // SAFETY: EL2 owns the reserved snapshot. Guests have not started, and the
    // validated layouts put both source and shared RAM outside the snapshot.
    unsafe {
        for (start, size) in regions {
            let saved = SAVED + (start - BOOT_START);
            core::ptr::copy_nonoverlapping(start as *const u8, saved as *mut u8, size);
        }
        core::ptr::write_bytes(SHM as *mut u8, 0, SHM_BYTES);
        clean_data_to_poc(SHM, SHM_BYTES);
    }
    linux
}

fn retire(cpu: usize) {
    // SAFETY: Called on this dedicated CPU at EL2 with IRQs masked. No device
    // can DMA into this profile and no other VM shares its timer PPIs.
    unsafe {
        write_cntv_ctl_el0(0);
        core::arch::asm!("msr cntp_ctl_el0, xzr", options(nostack, nomem));
        write_ich_hcr_el2(0);
        for index in 0..num_list_registers() {
            write_ich_lr(index, 0);
        }
        write_ich_vmcr_el2(0);
        write_icc_dir_el1(timer_irq::EL1_VIRT);
        dsb_sy();
        if PCPU_VM_ID[cpu].load(Ordering::Relaxed) != 0 {
            // Only these two dedicated CPUs ever install this VMID.
            tlbi_vmalls12e1();
        }
        write_hcr_el2(lifecycle::IDLE_HCR_EL2);
        write_vttbr_el2(0);
        isb();
    }
    PCPU_VM_ID[cpu].store(0, Ordering::Release);
}

pub fn park_secondary(frame: &mut TrapFrame) {
    retire(SECONDARY);
    *frame = lifecycle::idle_frame();
    PARKED.store(true, Ordering::Release);
}

pub fn cpu_on() {
    START.store(true, Ordering::Release);
    send_kick_mask(1 << SECONDARY, BSP);
}

pub fn start_secondary(frame: &mut TrapFrame) {
    let mut guard = HYPERVISOR_STATE.lock();
    if RESET.load(Ordering::Acquire) || !START.swap(false, Ordering::AcqRel) {
        return;
    }
    PARKED.store(false, Ordering::Release);
    let state = guard.as_mut().expect("runtime installed");
    let vm = state.partitions.get(VM).expect("Linux exists");
    let vcpu = &vm.vcpus[SECONDARY];
    lifecycle::reset_private_registers();
    ic_iallu();
    install_guest_context(vcpu, vm.stage2.vttbr_el2());
    *frame = vcpu.trap_frame;
    PCPU_VM_ID[SECONDARY].store(VM.as_usize(), Ordering::Release);
}

pub fn pending() -> bool {
    RESET.load(Ordering::Acquire)
}

pub fn request(cpu: usize, frame: &mut TrapFrame) {
    {
        // Serialize reset admission with the secondary's transition to running.
        let _guard = HYPERVISOR_STATE.lock();
        RESET.store(true, Ordering::Release);
    }
    if cpu == SECONDARY {
        park_secondary(frame);
        send_kick_mask(1 << BSP, SECONDARY);
    } else {
        restart(frame);
    }
}

pub fn restart(frame: &mut TrapFrame) {
    let begin = read_cntpct();
    START.store(false, Ordering::Release);
    send_kick_mask(1 << SECONDARY, BSP);
    while !PARKED.load(Ordering::Acquire) {
        if read_cntpct() - begin >= u64::from(read_cntfrq_hz()) {
            kprintln!("[LINUX-RESET] secondary quiesce timed out");
            retire(BSP);
            *frame = lifecycle::idle_frame();
            return;
        }
        core::hint::spin_loop();
    }
    retire(BSP);
    let stopped = read_cntpct();
    kprintln!("[LINUX-RESET] Linux CPUs quiesced");

    let regions = {
        let guard = HYPERVISOR_STATE.lock();
        let state = guard.as_ref().expect("runtime installed");
        payload_regions(&state.linux_boot.vms[0].os_images)
    };
    // SAFETY: Both Linux CPUs are stopped. Do the bulk restore without the
    // global VM lock so the RTOS can continue handling timer interrupts.
    // Linux owns the rest of its RAM and initializes it on boot.
    unsafe {
        for (start, size) in regions {
            let saved = SAVED + (start - BOOT_START);
            core::ptr::copy_nonoverlapping(saved as *const u8, start as *mut u8, size);
            clean_data_to_poc(start, size);
        }
    }
    ic_iallu();
    let restored = read_cntpct();

    let mut guard = HYPERVISOR_STATE.lock();
    let state = guard.as_mut().expect("runtime installed");
    // SAFETY: Both CPUs have retired their local interrupt and translation state.
    let replaced = unsafe {
        state
            .partitions
            .remove_quiesced(VM, &mut state.alloc, &mut state.sched)
    }
    .and_then(|()| {
        state.partitions.add_from_config(
            &state.linux_boot.vms[0],
            &state.linux_boot,
            &mut state.alloc,
            &mut state.sched,
            read_cntpct(),
        )
    });
    if let Err(error) = replaced {
        drop(guard);
        kprintln!("[LINUX-RESET] Linux partition rebuild failed: {error:?}");
        *frame = lifecycle::idle_frame();
        return;
    }
    let _ = state.sched.schedule_next(BSP as u32);
    state.partitions.mark_running(VcpuKey::new(VM, VcpuId::BSP));
    let vm = state.partitions.get_mut(VM).expect("Linux recreated");
    vm.vdev_bus
        .pl011_mut()
        .expect("Linux virtual UART")
        .set_tx_hook(Some(console::vm0_pl011_tx_hook));
    let vcpu = &vm.vcpus[BSP];
    *frame = vcpu.trap_frame;
    lifecycle::reset_private_registers();
    install_guest_context(vcpu, vm.stage2.vttbr_el2());
    PCPU_VM_ID[BSP].store(VM.as_usize(), Ordering::Release);
    RESET.store(false, Ordering::Release);
    drop(guard);

    let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let ready = read_cntpct();
    let restore_us = (ready - begin) * 1_000_000 / read_cntfrq_hz();
    kprintln!("[LINUX-RESET] generation={generation} restore_us={restore_us} begin={begin} stopped={stopped} restored={restored} ready={ready}");
}
