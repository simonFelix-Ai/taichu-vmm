// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! `taichu-core`: Core EL2 hypervisor subsystems for the Taichu Type-1 Hypervisor.
//!
//! Provides `#![no_std]` (+ `alloc`) implementations of:
//! - [`mm`]: Deterministic physical frame & buddy allocator with double-free detection and per-VM quotas
//! - [`sync`]: IRQ-safe EL2 `DAIF` spinlock (`IrqSafeSpinLock`)
//! - [`telemetry`]: IRQ-safe circular audit & telemetry ring buffer (`TelemetryRing`)
//! - [`vcpu`] & [`sched`]: Static pCPU-pinned 256-level preemptive priority scheduler with VM fault containment
//! - [`vm`]: `VmPartition` lifecycle, Stage-2 mapping, vGICv3 binding, and `PartitionManager`
//! - [`vdev`]: `VdevBus` MMIO dispatch + `Vpl011`, strict deny-by-default `Vsyscfg`, `Vpci`, `IvshmemDevice`, `VirtioMmioTrap`
//! - [`trap`] & [`hypercall`]: EL2 Data Abort / HVC64 / SMC64 / SysReg / IRQ trap router and Taichu Hypercall ABI

#![cfg_attr(not(any(feature = "std", test)), no_std)]

extern crate alloc;

pub mod hypercall;
pub mod mm;
pub mod sched;
pub mod sync;
pub mod telemetry;
pub mod trap;
pub mod vcpu;
pub mod vdev;
pub mod vm;

pub use hypercall::{
    abi as hypercall_abi, dispatch_hypercall, HypercallOp, HypercallOutcome, HypercallStatus,
    TAICHU_ABI_VERSION,
};
pub use mm::{MemoryError, PhysFrameAllocator, VmFrameQuota};
pub use sched::{
    PriorityScheduler, SchedDecision, SchedError, VcpuKey, CONFIG_MAX_PRIORITY, IDLE_PRIORITY,
    MAX_GUEST_PRIORITY,
};
pub use sync::{IrqSafeSpinLock, IrqSafeSpinLockGuard};
pub use telemetry::{
    AuditEvent, AuditEventKind, LogLevel, TelemetryRing, DEFAULT_TELEMETRY_CAPACITY,
    GLOBAL_TELEMETRY,
};
pub use trap::{handle_irq_trap, handle_sync_trap, IrqTrapOutcome, TrapOutcome};
pub use vcpu::{FaultReason, Vcpu, VcpuFaultInfo, VcpuState};
pub use vdev::{
    IvshmemDevice, IvshmemDoorbellEvent, MmioDevice, VdevBus, VdevError, VdevSlot, VirtioMmioTrap,
    VirtioQueueKick, Vpci, VpciBar, VpciFunction, VpciMsiCap, VpciMsixCap, Vpl011, Vsyscfg,
};
pub use vm::{FaultState, PartitionManager, VmError, VmLifecycleState, VmPartition};
