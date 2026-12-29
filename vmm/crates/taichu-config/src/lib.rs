// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! `taichu-config` provides the single-source-of-truth configuration schema,
//! static safety/conflict validation, and compact binary `.h1cfg` codec (`#![no_std]`
//! with zero `serde` overhead for bare-metal `taichu-kernel`), plus `std`-gated
//! hardware board presets, industry scenarios, 1-click conflict auto-fixer,
//! and DTS/DTB/QEMU exporters.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

pub mod boot;
pub mod codec;
pub mod error;
pub mod schema;
pub mod validator;

#[cfg(feature = "std")]
pub mod autofix;
#[cfg(feature = "std")]
pub mod export_dts;
#[cfg(feature = "std")]
pub mod export_qemu;
#[cfg(feature = "std")]
pub mod presets;
#[cfg(feature = "std")]
pub mod scenarios;

#[cfg(feature = "std")]
pub use autofix::{auto_fix_config, AutoFixReport};
pub use codec::{
    decode_h1cfg, encode_h1cfg, HyperConfigBlob, HyperConfigBlobHeader, H1CFG_FLAG_COMPACT_BIN,
    H1CFG_HEADER_LEN, H1CFG_MAGIC, H1CFG_VERSION,
};
pub use error::ConfigError;
#[cfg(feature = "std")]
pub use export_dts::{compile_dts_to_dtb, export_system_dts, export_vm_dts, render_vm_dts};
#[cfg(feature = "std")]
pub use export_qemu::{export_qemu_script, QemuLaunchOptions};
#[cfg(feature = "std")]
pub use presets::{
    atk_dlrk3588_preset, list_board_presets, preset_by_id, qemu_dual_os_preset, qemu_virt_preset,
};
#[cfg(feature = "std")]
pub use scenarios::{apply_scenario, list_scenarios, ScenarioInfo};
pub use schema::{
    format_bdf, parse_bdf, BoardPresetInfo, BootMetadata, Diagnostic, GicConfig, GicVersion,
    HardwarePlatform, HyperSystemConfig, IvshmemChannelConfig, IvshmemPeer, MemAttr, MemoryRegion,
    PassthroughDevice, PciHostRange, PciPassthroughConfig, SchedPolicy, Severity, SmmuConfig,
    SysRegAcl, TimerIrqs, UartConfig, UartKind, ValidationReport, VirtioDeviceConfig,
    VirtioDeviceKind, VmConfig, VmOsImages, VmType, GIC_MAX_INTID, GIC_PPI_BASE, GIC_SPI_BASE,
    PAGE_SIZE_4K,
};
pub use validator::validate_config;
