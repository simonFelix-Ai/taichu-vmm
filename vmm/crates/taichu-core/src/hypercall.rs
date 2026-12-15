// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Taichu EL2 Hypercall ABI and dispatcher.
//!
//! Uses SMCCC Vendor-Specific Hypervisor Service Call IDs (`0x8600_0000..=0x8600_0005`) so
//! hypercalls never collide with standard ARM PSCI (`0x8400_xxxx` / `0xC400_xxxx`).

use taichu_arch::context::TrapFrame;
use taichu_arch::VcpuId;

use crate::telemetry::{AuditEventKind, LogLevel, TelemetryRing, DEFAULT_TELEMETRY_CAPACITY};
use crate::vm::VmPartition;

/// Taichu Hypercall ABI version (`1.0` = `0x0001_0000`).
pub const TAICHU_ABI_VERSION: u64 = 0x0001_0000;

/// SMCCC Vendor-Specific Hypercall function IDs.
pub mod abi {
    pub const GET_VERSION: u64 = 0x8600_0000;
    pub const CONSOLE_PUTCHAR: u64 = 0x8600_0001;
    pub const IVSHMEM_NOTIFY: u64 = 0x8600_0002;
    pub const VM_YIELD: u64 = 0x8600_0003;
    pub const VM_SHUTDOWN: u64 = 0x8600_0004;
    pub const GET_TELEMETRY: u64 = 0x8600_0005;
}

/// Standard hypercall return status codes placed in `x0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum HypercallStatus {
    Ok = 0,
    NotSupported = -1,
    InvalidArg = -2,
    Denied = -3,
}

/// Decoded Taichu hypercall operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HypercallOp {
    GetVersion,
    ConsolePutchar {
        byte: u8,
    },
    IvshmemNotify {
        channel_idx: u16,
        target_peer: u16,
        vector_id: u16,
    },
    VmYield,
    VmShutdown,
    GetTelemetry {
        query_index: usize,
    },
}

impl HypercallOp {
    /// Decodes `x0..x3` from a guest `HVC #0` trap frame.
    pub const fn decode(x0: u64, x1: u64, x2: u64, x3: u64) -> Option<Self> {
        match x0 {
            abi::GET_VERSION => Some(Self::GetVersion),
            abi::CONSOLE_PUTCHAR => Some(Self::ConsolePutchar {
                byte: (x1 & 0xFF) as u8,
            }),
            abi::IVSHMEM_NOTIFY => Some(Self::IvshmemNotify {
                channel_idx: (x1 & 0xFFFF) as u16,
                target_peer: (x2 & 0xFFFF) as u16,
                vector_id: (x3 & 0xFFFF) as u16,
            }),
            abi::VM_YIELD => Some(Self::VmYield),
            abi::VM_SHUTDOWN => Some(Self::VmShutdown),
            abi::GET_TELEMETRY => Some(Self::GetTelemetry {
                query_index: x1 as usize,
            }),
            _ => None,
        }
    }
}

/// Action requested by [`dispatch_hypercall`] for the trap router / scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HypercallOutcome {
    /// Resume executing the calling vCPU (`x0..x3` updated in `TrapFrame`).
    Resume,
    /// Calling vCPU yielded its remaining time slice.
    Yield,
    /// Calling VM requested clean shutdown (`VmShutdown`).
    ShutdownVm,
}

/// Executes a decoded Taichu hypercall against `vm` and `telemetry`, writing return values
/// into `frame.x[0..4]`.
pub fn dispatch_hypercall(
    vm: &mut VmPartition,
    vcpu_id: VcpuId,
    frame: &mut TrapFrame,
    telemetry: &TelemetryRing<DEFAULT_TELEMETRY_CAPACITY>,
) -> HypercallOutcome {
    let Some(op) = HypercallOp::decode(frame.x[0], frame.x[1], frame.x[2], frame.x[3]) else {
        frame.x[0] = HypercallStatus::NotSupported as i64 as u64;
        return HypercallOutcome::Resume;
    };

    telemetry.record(
        LogLevel::Debug,
        AuditEventKind::Hypercall,
        vm.id,
        vcpu_id,
        0,
        frame.x[0] as u32,
        frame.x[1],
        frame.x[2],
    );

    match op {
        HypercallOp::GetVersion => {
            frame.x[0] = TAICHU_ABI_VERSION;
            HypercallOutcome::Resume
        }
        HypercallOp::ConsolePutchar { byte } => {
            if let Some(pl011) = vm.vdev_bus.pl011_mut() {
                let _ = crate::vdev::MmioDevice::write(pl011, 0x00, 1, byte as u64);
                frame.x[0] = HypercallStatus::Ok as i64 as u64;
            } else {
                frame.x[0] = HypercallStatus::NotSupported as i64 as u64;
            }
            HypercallOutcome::Resume
        }
        HypercallOp::IvshmemNotify {
            channel_idx,
            target_peer,
            vector_id,
        } => {
            // Reject truncated upper bits (> u16::MAX) and out-of-bounds peer/vector IDs.
            if frame.x[1] > u16::MAX as u64
                || frame.x[2] > u16::MAX as u64
                || frame.x[3] > u16::MAX as u64
            {
                frame.x[0] = HypercallStatus::InvalidArg as i64 as u64;
                return HypercallOutcome::Resume;
            }
            if let Some(ivshm) = vm.vdev_bus.ivshmem_devices_mut().nth(channel_idx as usize) {
                if ivshm.try_ring_doorbell(target_peer, vector_id) {
                    telemetry.record(
                        LogLevel::Info,
                        AuditEventKind::IvshmemDoorbell,
                        vm.id,
                        vcpu_id,
                        0,
                        vector_id as u32,
                        target_peer as u64,
                        channel_idx as u64,
                    );
                    frame.x[0] = HypercallStatus::Ok as i64 as u64;
                } else {
                    frame.x[0] = HypercallStatus::InvalidArg as i64 as u64;
                }
            } else {
                frame.x[0] = HypercallStatus::InvalidArg as i64 as u64;
            }
            HypercallOutcome::Resume
        }
        HypercallOp::VmYield => {
            frame.x[0] = HypercallStatus::Ok as i64 as u64;
            HypercallOutcome::Yield
        }
        HypercallOp::VmShutdown => {
            vm.shutdown();
            telemetry.record(
                LogLevel::Info,
                AuditEventKind::VmShutdown,
                vm.id,
                vcpu_id,
                0,
                0,
                0,
                0,
            );
            frame.x[0] = HypercallStatus::Ok as i64 as u64;
            HypercallOutcome::ShutdownVm
        }
        HypercallOp::GetTelemetry { query_index } => {
            let (total, buffered_len, maybe_ev) = if frame.x[1] <= usize::MAX as u64 {
                telemetry.get_at(query_index)
            } else {
                (telemetry.total_recorded(), telemetry.len(), None)
            };
            let buffered = buffered_len as u64;
            frame.x[0] = HypercallStatus::Ok as i64 as u64;
            frame.x[1] = (total << 32) | (buffered & 0xFFFF_FFFF);
            if let Some(ev) = maybe_ev {
                frame.x[2] = (ev.seq << 32)
                    | ((ev.kind as u64) << 16)
                    | ((ev.level as u64) << 8)
                    | (ev.vm_id.as_u16() as u64 & 0xFF);
                frame.x[3] = ev.addr;
            } else {
                frame.x[2] = 0;
                frame.x[3] = 0;
            }
            HypercallOutcome::Resume
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::PhysFrameAllocator;
    use crate::sched::PriorityScheduler;
    use crate::vm::tests::test_qemu_config;
    use crate::vm::PartitionManager;
    use taichu_arch::PhysAddr;

    #[test]
    fn hypercall_smccc_bounds_and_ivshmem_validation() {
        let cfg = test_qemu_config();
        let mut alloc =
            PhysFrameAllocator::new_host_arena(PhysAddr::new(0x4020_0000), 1024).unwrap();
        let mut sched = PriorityScheduler::new(4);
        let mut mgr =
            PartitionManager::create_all_from_config(&cfg, &mut alloc, &mut sched, 0).unwrap();
        let telemetry: TelemetryRing<256> = TelemetryRing::new(LogLevel::Debug);

        // Unknown hypercall ID -> NotSupported
        let mut frame = TrapFrame::new();
        frame.x[0] = 0x8600_FFFF;
        assert_eq!(
            dispatch_hypercall(&mut mgr.partitions[0], VcpuId::BSP, &mut frame, &telemetry),
            HypercallOutcome::Resume
        );
        assert_eq!(frame.x[0], HypercallStatus::NotSupported as i64 as u64);

        // Upper-bit overflow on channel_idx (0x1_0000 would have truncated to 0) -> InvalidArg!
        frame.x[0] = abi::IVSHMEM_NOTIFY;
        frame.x[1] = 0x1_0000;
        frame.x[2] = 1;
        frame.x[3] = 0;
        dispatch_hypercall(&mut mgr.partitions[0], VcpuId::BSP, &mut frame, &telemetry);
        assert_eq!(frame.x[0], HypercallStatus::InvalidArg as i64 as u64);

        // Out-of-bounds target_peer (>= max_peers = 2) -> InvalidArg!
        frame.x[0] = abi::IVSHMEM_NOTIFY;
        frame.x[1] = 0;
        frame.x[2] = 2;
        frame.x[3] = 0;
        dispatch_hypercall(&mut mgr.partitions[0], VcpuId::BSP, &mut frame, &telemetry);
        assert_eq!(frame.x[0], HypercallStatus::InvalidArg as i64 as u64);

        // Out-of-bounds vector_id (>= 32) -> InvalidArg!
        frame.x[0] = abi::IVSHMEM_NOTIFY;
        frame.x[1] = 0;
        frame.x[2] = 1;
        frame.x[3] = 32;
        dispatch_hypercall(&mut mgr.partitions[0], VcpuId::BSP, &mut frame, &telemetry);
        assert_eq!(frame.x[0], HypercallStatus::InvalidArg as i64 as u64);

        // Valid IVSHMEM_NOTIFY succeeds!
        frame.x[0] = abi::IVSHMEM_NOTIFY;
        frame.x[1] = 0;
        frame.x[2] = 1;
        frame.x[3] = 5;
        dispatch_hypercall(&mut mgr.partitions[0], VcpuId::BSP, &mut frame, &telemetry);
        assert_eq!(frame.x[0], HypercallStatus::Ok as i64 as u64);
    }
}
