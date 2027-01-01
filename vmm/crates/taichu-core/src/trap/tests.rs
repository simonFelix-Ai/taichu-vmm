// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use super::*;
use crate::hypercall::{abi, TAICHU_ABI_VERSION};
use crate::mm::PhysFrameAllocator;
use crate::vm::tests::{test_mmio_acl_config, test_qemu_config};
use crate::vm::{FaultState, PartitionManager, VmLifecycleState};
use taichu_arch::vpsci::func_id as psci_id;
use taichu_arch::{PhysAddr, VmId};

fn make_dabt_esr(is_write: bool, size: u8, srt: u8) -> u64 {
    let sas = match size {
        1 => 0u64,
        2 => 1,
        4 => 2,
        _ => 3,
    };
    let mut raw = (0x24u64 << 26) | (1 << 25) | (1 << 24) | (sas << 22) | ((srt as u64) << 16);
    if is_write {
        raw |= 1 << 6;
    }
    raw
}

#[test]
fn data_abort_vpl011_and_vsyscfg_fault_containment() {
    let cfg = test_mmio_acl_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x7600_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Debug);

    assert_eq!(
        sched.schedule_next(0),
        SchedDecision::Preempt {
            from: None,
            to: VcpuKey::new(VmId::new(1), VcpuId::new(0))
        }
    );

    // 1. Data Abort write to Vpl011 DR @ 0xfe66_0000 on Dom0
    let mut frame = TrapFrame::new();
    frame.elr_el2 = 0x1008_0100;
    frame.esr_el2 = make_dabt_esr(true, 1, 2);
    frame.x[2] = b'Z' as u64;
    frame.hpfar_el2 = (0xfe66_0000 >> 12) << 4;
    frame.far_el2 = 0;

    let out = handle_sync_trap(
        &mut mgr.partitions[0],
        0,
        &mut frame,
        &mut sched,
        &telemetry,
    );
    assert_eq!(out, TrapOutcome::AdvanceAndResume);
    assert_eq!(frame.elr_el2, 0x1008_0104);
    assert_eq!(
        mgr.partitions[0]
            .vdev_bus
            .pl011_mut()
            .unwrap()
            .drain_tx_string(),
        "Z"
    );

    // 2. Data Abort read to unconfigured CRU register @ 0xFDD2_0990 -> strict deny + isolated VM fault!
    let mut bad_frame = TrapFrame::new();
    bad_frame.elr_el2 = 0x4008_0200;
    bad_frame.esr_el2 = make_dabt_esr(false, 4, 3);
    bad_frame.hpfar_el2 = (0xFDD2_0000 >> 12) << 4;
    bad_frame.far_el2 = 0x990;

    let bad_out = handle_sync_trap(
        &mut mgr.partitions[1],
        0,
        &mut bad_frame,
        &mut sched,
        &telemetry,
    );
    assert_eq!(
        bad_out,
        TrapOutcome::FaultVm(FaultReason::SecurityViolation)
    );
    assert_eq!(mgr.partitions[1].lifecycle, VmLifecycleState::Faulted);
    assert!(matches!(
        mgr.partitions[1].fault_state,
        FaultState::Faulted {
            reason: FaultReason::SecurityViolation,
            ..
        }
    ));
    assert!(sched.is_vm_faulted(mgr.partitions[1].id));
    // Dom0 remains completely healthy!
    assert_eq!(mgr.partitions[0].fault_state, FaultState::Healthy);
}

#[test]
fn sgi_kicks_only_addressed_runnable_remote_pcpus() {
    let mut cfg = test_qemu_config();
    cfg.vms[0].vcpu_count = 4;
    cfg.vms[0].vcpu_affinity = alloc::vec![0, 3, 1, 2];
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
    let mut vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    vm.vcpus[1].state = VcpuState::Running;
    vm.vcpus[2].state = VcpuState::Ready;
    vm.vcpus[3].state = VcpuState::Halted;
    let mut sched = PriorityScheduler::new(4);
    let telemetry = TelemetryRing::new(LogLevel::Info);
    let mut frame = TrapFrame::new();
    // MSR ICC_SGI1R_EL1, X4
    frame.esr_el2 =
        (0x18 << 26) | (1 << 25) | (3 << 20) | (5 << 17) | (12 << 10) | (4 << 5) | (11 << 1);

    let mut send = |vm: &mut VmPartition, value| {
        frame.x[4] = value;
        let pc = frame.elr_el2;
        let mut kicks = alloc::vec::Vec::new();
        let outcome =
            handle_sync_trap_with_sgi(vm, 0, &mut frame, &mut sched, &telemetry, |pcpu| {
                kicks.push(pcpu)
            });
        assert_eq!(outcome, TrapOutcome::AdvanceAndResume);
        assert_eq!(frame.elr_el2, pc + 4);
        kicks
    };
    // Include self, vCPU 1, a halted vCPU and a nonexistent vCPU.
    assert_eq!(send(&mut vm, (5 << 24) | 0x800b), [3]);
    for i in 0..4 {
        assert_eq!(vm.vgic.is_pending(VcpuId::new(i), IrqId::new(5)), i != 2);
    }
    assert!(send(&mut vm, (6 << 24) | (1 << 16) | 2).is_empty()); // Invalid Aff1.
    assert!(!vm.vgic.is_pending(VcpuId::new(1), IrqId::new(6)));
    assert_eq!(send(&mut vm, (1 << 40) | (7 << 24)), [3, 1]); // Broadcast.
    assert!(!vm.vgic.is_pending(VcpuId::BSP, IrqId::new(7)));
}

#[test]
fn pending_doorbell_kicks_only_newly_enabled_remote_recipients() {
    use taichu_arch::gicv3::gicd;

    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry = TelemetryRing::new(LogLevel::Info);
    mgr.partitions[1].vcpus[1].state = VcpuState::Running;
    mgr.partitions[0]
        .vdev_bus
        .dispatch_write(GuestPhysAddr::new(0xb100_000c), 4, 1 << 16)
        .unwrap();
    assert_eq!(
        mgr.route_ivshmem_doorbells_with_kick(|_| panic!("disabled SPI")),
        1
    );

    let vm = &mut mgr.partitions[1];
    let mut write = |vm: &mut VmPartition, offset, val| {
        let ipa = vm.vgic_gicd_base.as_u64() + offset as u64;
        let mut frame = TrapFrame::new();
        frame.esr_el2 = make_dabt_esr(true, 4, 1);
        frame.hpfar_el2 = (ipa >> 12) << 4;
        frame.far_el2 = ipa & 0xfff;
        frame.x[1] = val;
        let mut kicks = alloc::vec::Vec::new();
        let outcome = handle_sync_trap_with_sgi(vm, 0, &mut frame, &mut sched, &telemetry, |cpu| {
            kicks.push(cpu)
        });
        assert_eq!(outcome, TrapOutcome::AdvanceAndResume);
        kicks
    };
    let route = gicd::IROUTER + 90 * 8;
    let enable = gicd::ISENABLER + 8;
    let bit = 1 << 26;
    let group = gicd::CTLR_ENABLE_GRP1_NS as u64;
    assert!(write(vm, route, 1).is_empty());
    assert!(write(vm, gicd::CTLR, group).is_empty());
    assert_eq!(write(vm, enable, bit), [3]); // VM1 vCPU1 is pinned to pCPU3
    assert!(write(vm, enable, bit).is_empty());
    assert!(write(vm, route, 0).is_empty()); // local refill
    assert_eq!(write(vm, route, 1), [3]);
    assert!(write(vm, route, 1).is_empty());
    assert!(write(vm, gicd::CTLR, 0).is_empty());
    assert_eq!(write(vm, gicd::CTLR, group), [3]);
    assert!(write(vm, gicd::CTLR, group).is_empty());
    assert!(write(vm, gicd::ICPENDR + 8, bit).is_empty());
    assert_eq!(write(vm, gicd::ISPENDR + 8, bit), [3]);
    assert!(write(vm, gicd::ISPENDR + 8, bit).is_empty());
    vm.vcpus[1].state = VcpuState::Halted;
    assert!(write(vm, gicd::ICENABLER + 8, bit).is_empty());
    assert!(write(vm, enable, bit).is_empty());
    assert!(vm.vgic.is_pending(VcpuId::new(1), IrqId::new(90)));
}

#[test]
fn remote_redistributor_wakes_only_newly_deliverable_private_irqs() {
    use taichu_arch::gicv3::gicr;

    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 32).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry = TelemetryRing::new(LogLevel::Info);
    let vm = &mut mgr.partitions[1];
    vm.vcpus[1].state = VcpuState::Running;
    let mut write = |vm: &mut VmPartition, target: usize, reg: usize, val| {
        let ipa = vm.vgic_gicr_base.as_u64() + (target * gicr::STRIDE_V3 + reg) as u64;
        let mut frame = TrapFrame::new();
        frame.esr_el2 = make_dabt_esr(true, 4, 1);
        frame.hpfar_el2 = (ipa >> 12) << 4;
        frame.far_el2 = ipa & 0xfff;
        frame.x[1] = val;
        let mut kicks = alloc::vec::Vec::new();
        let outcome = handle_sync_trap_with_sgi(vm, 0, &mut frame, &mut sched, &telemetry, |cpu| {
            kicks.push(cpu)
        });
        assert_eq!(outcome, TrapOutcome::AdvanceAndResume);
        kicks
    };
    let ppi = 1 << 23;
    assert!(write(vm, 1, gicr::ISPENDR0, ppi).is_empty());
    assert_eq!(write(vm, 1, gicr::ISENABLER0, ppi), [3]);
    assert!(write(vm, 1, gicr::ISENABLER0, ppi).is_empty());
    assert!(write(vm, 1, gicr::ICPENDR0, ppi).is_empty());
    assert_eq!(write(vm, 1, gicr::ISPENDR0, ppi), [3]);
    assert!(write(vm, 1, gicr::ISPENDR0, ppi).is_empty());
    assert_eq!(write(vm, 1, gicr::ISPENDR0, 1 << 7), [3]); // SGI
    assert!(write(vm, 0, gicr::ISPENDR0, 1 << 7).is_empty());
    vm.vcpus[1].state = VcpuState::Halted;
    assert!(write(vm, 1, gicr::ISPENDR0, 1 << 8).is_empty());
    assert!(vm.vgic.is_pending(VcpuId::new(1), IrqId::new(8)));
}

#[test]
fn vendor_calls_require_hvc_and_an_exact_function_id() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
    let mut vm = VmPartition::create_from_config(&cfg.vms[0], &cfg, &mut alloc, 0).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let telemetry = TelemetryRing::new(LogLevel::Debug);
    let mut frame = TrapFrame::new();
    for (ec, id) in [
        (0x17, abi::GET_VERSION),
        (0x16, (1 << 32) | abi::GET_VERSION),
        (0x16, 0x86ff_ffff),
    ] {
        frame.esr_el2 = (ec << 26) | (1 << 25);
        frame.x[0] = id;
        handle_sync_trap(&mut vm, 0, &mut frame, &mut sched, &telemetry);
        assert_eq!(frame.x[0], u64::MAX);
    }
    assert!(telemetry.is_empty());
}

#[test]
fn hvc64_vpsci_cpu_on_and_hypercalls() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Debug);

    // HVC GetVersion
    let mut frame = TrapFrame::new();
    frame.esr_el2 = (0x16u64 << 26) | (1 << 25);
    frame.x[0] = abi::GET_VERSION;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::Resume
    );
    assert_eq!(frame.x[0], TAICHU_ABI_VERSION);

    // HVC ConsolePutchar + GetTelemetry
    frame.x[0] = abi::CONSOLE_PUTCHAR;
    frame.x[1] = b'!' as u64;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::Resume
    );
    assert_eq!(
        mgr.partitions[0]
            .vdev_bus
            .pl011_mut()
            .unwrap()
            .drain_tx_string(),
        "!"
    );

    frame.x[0] = abi::GET_TELEMETRY;
    frame.x[1] = 0;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::Resume
    );
    assert_eq!(frame.x[0], 0);
    assert!((frame.x[1] >> 32) >= 2);

    // HVC PSCI CPU_ON for vCPU 1
    frame.x[0] = psci_id::CPU_ON_64 as u64;
    frame.x[1] = 1; // MPIDR aff0 = 1
    frame.x[2] = 0x5008_4000;
    frame.x[3] = 0xDEAD_BEEF;
    let out = handle_sync_trap(
        &mut mgr.partitions[0],
        0,
        &mut frame,
        &mut sched,
        &telemetry,
    );
    assert_eq!(
        out,
        TrapOutcome::PsciCpuOn {
            target_vcpu: VcpuId::new(1),
            entry_point: GuestPhysAddr::new(0x5008_4000),
            context_id: 0xDEAD_BEEF,
        }
    );
    assert_eq!(mgr.partitions[0].vcpus[1].state, VcpuState::Ready);
    assert_eq!(mgr.partitions[0].vcpus[1].trap_frame.x[0], 0xDEAD_BEEF);
}

#[test]
fn data_abort_xzr_sign_extend_unsigned_mask_and_s1ptw() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Debug);

    // 1. Write from XZR (SRT == 31) to PL011 DR @ 0x0900_0000 must write byte 0 without reading SP!
    let mut frame = TrapFrame::new();
    frame.elr_el2 = 0x5008_0000;
    frame.sp_el0 = 0xDEAD_BEEF;
    frame.sp_el1 = 0xCAFE_BABE;
    frame.x.fill(0x55);
    frame.esr_el2 = make_dabt_esr(true, 1, 31);
    frame.hpfar_el2 = (0x0900_0000 >> 12) << 4;
    frame.far_el2 = 0x000;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::AdvanceAndResume
    );
    assert_eq!(frame.elr_el2, 0x5008_0004);
    assert_eq!(
        mgr.partitions[0].vdev_bus.pl011_mut().unwrap().drain_tx(),
        alloc::vec![0u8]
    );

    // 2. Read into XZR (SRT == 31) from PL011 FR @ 0x0900_0018 must discard value without corrupting SP/regs.
    frame.esr_el2 = make_dabt_esr(false, 4, 31);
    frame.far_el2 = 0x018;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::AdvanceAndResume
    );
    assert_eq!(frame.sp_el0, 0xDEAD_BEEF);
    assert_eq!(frame.sp_el1, 0xCAFE_BABE);
    assert!(frame.x.iter().all(|&r| r == 0x55));

    // 3. Sign-extension (SSE = 1) on 1-byte load of 0x90 (PL011 FR = FR_RXFE | FR_TXFE = 0x90):
    //    - SF = 0 (32-bit W0) -> 0xFFFF_FF90
    //    - SF = 1 (64-bit X0) -> 0xFFFF_FFFF_FFFF_FF90
    frame.esr_el2 = make_dabt_esr(false, 1, 0) | (1 << 21); // SSE=1, SF=0
    frame.far_el2 = 0x018;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::AdvanceAndResume
    );
    assert_eq!(frame.x[0], 0xFFFF_FF90);

    frame.esr_el2 = make_dabt_esr(false, 1, 1) | (1 << 21) | (1 << 15); // SSE=1, SF=1
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::AdvanceAndResume
    );
    assert_eq!(frame.x[1], 0xFFFF_FFFF_FFFF_FF90u64);

    // 4. Unsigned 1-byte load (SSE = 0) of PL011 CR (0x0301) must zero-extend byte 0x01 only!
    frame.esr_el2 = make_dabt_esr(false, 1, 2); // SSE=0
    frame.far_el2 = 0x030;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::AdvanceAndResume
    );
    assert_eq!(frame.x[2], 0x01);

    // 5. Trapped SMC64 must advance ELR_EL2 by 4 bytes (unlike HVC64).
    let mut smc_frame = TrapFrame::new();
    smc_frame.elr_el2 = 0x5008_1000;
    smc_frame.esr_el2 = (0x17u64 << 26) | (1 << 25);
    smc_frame.x[0] = psci_id::PSCI_VERSION as u64;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut smc_frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::AdvanceAndResume
    );
    assert_eq!(smc_frame.elr_el2, 0x5008_1004);

    // 6. S1PTW=1 Data Abort must contain VM fault rather than emulating MMIO.
    let mut s1ptw_frame = TrapFrame::new();
    s1ptw_frame.esr_el2 = make_dabt_esr(false, 4, 0) | (1 << 7); // S1PTW = 1
    s1ptw_frame.hpfar_el2 = (0x0900_0000 >> 12) << 4;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[1],
            0,
            &mut s1ptw_frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::FaultVm(FaultReason::DataAbort)
    );
}

#[test]
fn denied_reset_can_resume_after_the_call_on_both_psci_conduits() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4200_0000), 16).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Debug);
    // Hardware advances ELR for HVC (0x16), but leaves it at the trapped SMC (0x17).
    for (ec, saved_elr) in [(0x16u64, 0x5008_0004), (0x17, 0x5008_0000)] {
        let mut frame = TrapFrame::new();
        frame.elr_el2 = saved_elr;
        frame.esr_el2 = (ec << 26) | (1 << 25);
        frame.x[0] = psci_id::SYSTEM_RESET as u64;
        assert_eq!(
            handle_sync_trap(
                &mut mgr.partitions[0],
                0,
                &mut frame,
                &mut sched,
                &telemetry
            ),
            TrapOutcome::ResetVm
        );
        assert_eq!(frame.elr_el2, 0x5008_0004);
    }
}

#[test]
fn psci_mpidr_validation_and_cpu_off_then_cpu_on_reschedule() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Debug);

    // Upper 32 bits non-zero in x0 must NOT alias PSCI_VERSION!
    let mut frame = TrapFrame::new();
    frame.esr_el2 = (0x16u64 << 26) | (1 << 25);
    frame.x[0] = (1u64 << 32) | (psci_id::PSCI_VERSION as u64);
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::Resume
    );
    assert_eq!(
        frame.x[0],
        crate::hypercall::HypercallStatus::NotSupported as i64 as u64
    );

    // PSCI CPU_ON with non-zero Aff1 (0x101) must NOT match vCPU 1 (Aff0=1)!
    frame.x[0] = psci_id::CPU_ON_64 as u64;
    frame.x[1] = 0x101;
    frame.x[2] = 0x5008_4000;
    frame.x[3] = 0;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            0,
            &mut frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::Resume
    );
    assert_eq!(
        frame.x[0],
        taichu_arch::vpsci::PsciStatus::InvalidParameters as i64 as u64
    );

    // Power on vCPU 1, then CPU_OFF vCPU 1, then CPU_ON vCPU 1 again: scheduler MUST wake it!
    frame.x[0] = psci_id::CPU_ON_64 as u64;
    frame.x[1] = 1;
    frame.x[2] = 0x5008_4000;
    frame.x[3] = 0x1234;
    assert!(matches!(
        handle_sync_trap(&mut mgr.partitions[0], 0, &mut frame, &mut sched, &telemetry),
        TrapOutcome::PsciCpuOn { target_vcpu, .. } if target_vcpu == VcpuId::new(1)
    ));

    let mut off_frame = TrapFrame::new();
    off_frame.esr_el2 = (0x16u64 << 26) | (1 << 25);
    off_frame.x[0] = psci_id::CPU_OFF as u64;
    assert_eq!(
        handle_sync_trap(
            &mut mgr.partitions[0],
            1,
            &mut off_frame,
            &mut sched,
            &telemetry
        ),
        TrapOutcome::VcpuOff
    );
    let key1 = VcpuKey::new(mgr.partitions[0].id, VcpuId::new(1));
    assert_eq!(sched.vcpu_state(key1), Some(VcpuState::Halted));

    // Now bring vCPU 1 back online via PSCI CPU_ON -> scheduler transitions it out of Halted!
    frame.x[0] = psci_id::CPU_ON_64 as u64;
    frame.x[1] = 1;
    frame.x[2] = 0x5008_5000;
    frame.x[3] = 0x5678;
    assert!(matches!(
        handle_sync_trap(&mut mgr.partitions[0], 0, &mut frame, &mut sched, &telemetry),
        TrapOutcome::PsciCpuOn { target_vcpu, .. } if target_vcpu == VcpuId::new(1)
    ));
    assert!(matches!(
        sched.vcpu_state(key1),
        Some(VcpuState::Ready | VcpuState::Running)
    ));
}

#[test]
fn failed_mmio_keeps_pc_and_registers_and_audits_before_containment() {
    let cfg = test_mmio_acl_config();
    for (ipa, write, kind, reason) in [
        (
            0xfdd2_0990u64,
            true,
            AuditEventKind::SysRegAclDenied,
            FaultReason::SecurityViolation,
        ),
        (
            0xfdd2_0990,
            false,
            AuditEventKind::SysRegAclDenied,
            FaultReason::SecurityViolation,
        ),
        (
            0xdead_0000,
            true,
            AuditEventKind::MmioTrap,
            FaultReason::DataAbort,
        ),
        (
            0xdead_0000,
            false,
            AuditEventKind::MmioTrap,
            FaultReason::DataAbort,
        ),
    ] {
        let mut alloc =
            PhysFrameAllocator::new_host_arena(PhysAddr::new(0x7600_0000), 1024).unwrap();
        let mut sched = PriorityScheduler::new(4);
        let mut mgr =
            PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
        let telemetry = TelemetryRing::new(LogLevel::Info);
        let mut frame = TrapFrame::new();
        frame.elr_el2 = 0x4008_0100;
        frame.x[3] = 0xffff_ffff_0123_4567;
        frame.esr_el2 = make_dabt_esr(write, 4, 3);
        frame.hpfar_el2 = (ipa >> 12) << 4;
        frame.far_el2 = ipa & 0xfff;
        let outcome = handle_sync_trap(
            &mut mgr.partitions[1],
            0,
            &mut frame,
            &mut sched,
            &telemetry,
        );
        assert_eq!(outcome, TrapOutcome::FaultVm(reason));
        assert_eq!(frame.elr_el2, 0x4008_0100);
        assert_eq!(frame.x[3], 0xffff_ffff_0123_4567);
        let events = telemetry.drain_all();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, kind);
        assert_eq!(events[0].addr, ipa);
        assert_eq!(events[0].code, frame.esr().iss());
        assert_eq!(events[0].detail, if write { 0x0123_4567 } else { 0 });
        assert_eq!(events[1].kind, AuditEventKind::VmFaulted);
    }
}

#[test]
fn gic_reads_and_writes_agree_on_frame_selection_and_boundaries() {
    let cfg = test_qemu_config();
    let mut alloc = PhysFrameAllocator::new_host_arena(PhysAddr::new(0x7600_0000), 1024).unwrap();
    let mut sched = PriorityScheduler::new(4);
    let mut mgr =
        PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
    let vm = &mut mgr.partitions[0];
    let gicr = vm.vgic_gicr_base.as_u64();
    let enable = |cpu: u64| GuestPhysAddr::new(gicr + 0x2_0000 * cpu + 0x1_0100);
    let bit = 1 << 27;
    assert!(vm.try_vgic_write(enable(1), 4, bit));
    assert_eq!(
        vm.try_vgic_read(VcpuId::BSP, enable(1), 4).unwrap() & bit,
        bit
    );
    assert_eq!(
        vm.try_vgic_read(VcpuId::BSP, enable(0), 4).unwrap() & bit,
        0
    );
    for addr in [
        vm.vgic_gicd_base.as_u64() + vm.vgic_gicd_size - 2,
        gicr + vm.vgic_gicr_size - 2,
        u64::MAX - 1,
    ] {
        let ipa = GuestPhysAddr::new(addr);
        assert_eq!(vm.try_vgic_read(VcpuId::BSP, ipa, 4), None);
        assert!(!vm.try_vgic_write(ipa, 4, 0));
    }
}
