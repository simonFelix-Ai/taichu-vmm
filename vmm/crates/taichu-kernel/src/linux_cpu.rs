// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial

//! PSCI hotplug on the two dedicated Linux CPUs. Each physical CPU boots
//! once and waits at EL2 between guest CPU_OFF and CPU_ON calls.

#[cfg(feature = "rk3588")]
use core::sync::atomic::AtomicBool;
use core::sync::atomic::Ordering;

use taichu_arch::context::TrapFrame;
use taichu_arch::sysreg::ic_iallu;
use taichu_arch::VmId;
use taichu_core::VcpuState;

use crate::{install_guest_context, lifecycle, HYPERVISOR_STATE, PCPU_VM_ID};

#[cfg(feature = "rk3588")]
pub const BSP: usize = 0;
pub const SECONDARY: usize = 1;
pub const VM: VmId = VmId::new(1);
#[cfg(feature = "rk3588")]
pub static SECONDARY_PARKED: AtomicBool = AtomicBool::new(false);

pub fn park(cpu: usize, frame: &mut TrapFrame) {
    lifecycle::retire_guest(cpu, VM);
    *frame = lifecycle::idle_frame();
    #[cfg(feature = "rk3588")]
    if cpu == SECONDARY {
        SECONDARY_PARKED.store(true, Ordering::Release);
        // Also wake an idle BSP if the acknowledgement arrived after its timeout.
        if crate::linux_restart::pending() {
            crate::send_kick_mask(1 << BSP, SECONDARY);
        }
    }
}

/// Called only on the target CPU at first boot or on an EL2 wake interrupt.
pub fn start_if_ready(cpu: usize, frame: &mut TrapFrame) {
    let mut guard = HYPERVISOR_STATE.lock();
    #[cfg(feature = "rk3588")]
    if crate::linux_restart::pending() {
        return;
    }
    let state = guard.as_mut().expect("runtime installed");
    let vm = state.partitions.get_mut(VM).expect("Linux exists");
    // The dual-OS profile pins Linux vCPU i to pCPU i. CPU_ON prepares the
    // entry frame and sets Ready under this same lock, even if the SGI
    // arrived before the secondary initialized its interrupt interface.
    let vcpu = &mut vm.vcpus[cpu];
    if vcpu.state != VcpuState::Ready {
        return;
    }
    #[cfg(feature = "rk3588")]
    if cpu == SECONDARY {
        SECONDARY_PARKED.store(false, Ordering::Release);
    }
    lifecycle::reset_private_registers();
    ic_iallu();
    install_guest_context(vcpu, &vm.stage2, &state.alloc);
    *frame = vcpu.trap_frame;
    vcpu.state = VcpuState::Running;
    // An SPI routed here while this CPU was offline has no wakeup of its own.
    vm.vgic.sync_to_lrs(vcpu.id, &mut crate::hardware_lrs(cpu));
    PCPU_VM_ID[cpu].store(VM.as_usize(), Ordering::Release);
    #[cfg(not(feature = "rk3588"))]
    crate::kprintln!(
        "[TAICHU-EL2] pCPU {cpu} launching '{}' vCPU {cpu} @ {:#018x}",
        vm.name,
        frame.elr_el2,
    );
}
