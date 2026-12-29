// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! `taichu-arch`: Commercial-grade ARMv8-A EL2 architecture crate for the Taichu Type-1 Hypervisor.
//!
//! Designed as a `#![no_std]` crate (requiring `alloc`) with zero external dependencies so the
//! Trusted Computing Base (TCB) remains minimal and auditable. All `aarch64` inline assembly and
//! `global_asm!` blocks are gated behind `#[cfg(target_arch = "aarch64")]` so the state machines,
//! page table walker, vGICv3, vPSCI, and register decoders can be exhaustively unit-tested on
//! `x86_64` hosts.

#![cfg_attr(not(any(feature = "std", test)), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]
#![warn(missing_docs)]

extern crate alloc;

pub mod boot;
pub mod context;
pub mod gicv3;
pub mod mmu;
pub mod smmuv3;
pub mod sysreg;
pub mod timer;
pub mod types;
pub mod uart;
pub mod vgicv3;
pub mod vpsci;

pub use types::{
    GuestPhysAddr, IrqId, PhysAddr, VcpuId, VirtAddr, VmId, PAGE_MASK, PAGE_SHIFT, PAGE_SIZE,
};
