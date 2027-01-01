// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Physical resources supported by the shipped kernels. Select the profile from
//! trusted build features, never from a board name or SMMU node in the guest config.
//! The general-purpose validator and exporters can still describe other hardware.

use crate::{parse_bdf, HyperSystemConfig, MemAttr, VmConfig, PAGE_SIZE_4K};

// Shared by the boot presets, EL2 admission and runtime slot replacement.
pub const EL2_RAM_START: u64 = 0x4000_0000;
/// Physical base of the raw kernel, matching taichu-kernel/aarch64-qemu.ld.
pub const EL2_IMAGE_BASE: u64 = 0x4020_0000;
pub const DUAL_SHARED_BASE: u64 = 0x7000_0000;
pub const SHARED_SIZE: u64 = 0x0020_0000;
pub const RTOS_SLOT_BASE: u64 = 0x7200_0000;
pub const RTOS_SLOT_SIZE: u64 = 0x0400_0000;
pub const SNAPSHOT_BASE: u64 = 0x4400_0000;
pub const SNAPSHOT_SIZE: u64 = 0x05e0_0000;
pub const LINUX_IMAGE_BASE: u64 = 0x5020_0000;
const LINUX_RAM_START: u64 = 0x5000_0000;
const SMOKE_RTOS_BASE: u64 = 0x5800_0000;
const SMOKE_SHARED_BASE: u64 = 0x5e00_0000;

pub const CAN1_BASE: u64 = 0xfea6_0000;
pub const CAN1_IRQ: u32 = 374;
pub const MODEL_RAM_BASE: u64 = 0x8000_0000;
pub const MODEL_RAM_SIZE: u64 = 0x5000_0000;
// The loader reserves the upper half for Linux to unpack the initramfs.
pub const MODEL_INITRD_CAPACITY: u64 = MODEL_RAM_SIZE / 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KernelProfile {
    /// Embedded EL1 verification guest on the 512 MiB QEMU machine.
    QemuSmoke,
    /// Embedded EL1 verification guest on RK3588.
    Rk3588Smoke,
    /// QEMU and RK3588 dual OS share the same 1 GiB layout.
    DualOs,
    /// RK3588 qualification, with PIO CAN1 on the RTOS CPU.
    Rk3588Qualification,
    /// Qualification plus a second, Linux-only RAM bank.
    Rk3588Workloads,
}

fn within(start: u64, size: u64, low: u64, high: u64) -> bool {
    start >= low && size != 0 && start.checked_add(size).is_some_and(|end| end <= high)
}

// Check the full reservation against one writable mapping of this VM.
fn private_payload(vm: &VmConfig, pa: u64, ipa: u64, size: u64) -> bool {
    (pa | ipa) & 3 == 0
        && vm.memory.iter().any(|r| {
            r.attr == MemAttr::NormalWriteBack
                && !r.read_only
                && r.host_end()
                    .is_some_and(|end| within(pa, size, r.host_pa, end))
                && r.guest_ipa.checked_add(pa - r.host_pa) == Some(ipa)
        })
}

// Only these low payloads may be accessed through the EL2 identity map.
fn payload(vm: &VmConfig, pa: u64, ipa: u64, size: u64) -> bool {
    within(
        pa,
        size,
        LINUX_RAM_START,
        KernelProfile::DualOs.el2_ram_end(),
    ) && private_payload(vm, pa, ipa, size)
}

// Fixed accesses in taichu-kernel/src/guest.rs. The embedded verification
// guest has no device tree from which to discover alternative addresses.
fn check_smoke_guest(cfg: &HyperSystemConfig, vm: &VmConfig) -> Result<(), &'static str> {
    if vm.vcpu_affinity.first() != Some(&0) {
        return Err("embedded guest BSP must run on CPU 0");
    }
    // EL2 installs the embedded guest in one translated page. The external
    // kernel_load_pa and kernel_size fields are unused on this path.
    let entry = vm.os_images.kernel_entry_ipa;
    if entry % PAGE_SIZE_4K != 0
        || !vm.memory.iter().any(|region| {
            region.attr == MemAttr::NormalWriteBack
                && !region.read_only
                && region
                    .guest_end()
                    .is_some_and(|end| within(entry, PAGE_SIZE_4K, region.guest_ipa, end))
        })
    {
        return Err("embedded guest entry requires a page of private writable executable RAM");
    }
    if !vm.virtual_pl011 || cfg.platform.uart.base_addr != 0x0900_0000 {
        return Err("embedded guest requires a virtual PL011 at 0x09000000");
    }
    let mounts = || vm.doorbells(&cfg.ivshmem_channels);
    // IVSHMEM_NOTIFY uses mount 0 and target peer 1. The PCI ID probe
    // independently reads the first dword at the absolute ECAM address.
    if !mounts()
        .next()
        .is_some_and(|(i, peer, _)| peer == 0 && cfg.ivshmem_channels[i].peers.len() >= 2)
    {
        return Err("embedded guest needs peer 1 on its first IVSHMEM channel");
    }
    let (ecam, _) = cfg.platform.virtual_ecam();
    if !mounts().any(|(i, peer, _)| {
        parse_bdf(&cfg.ivshmem_channels[i].peers[peer].bdf).is_some_and(|bdf| {
            cfg.platform.ecam_contains_bdf(bdf)
                && ecam.checked_add(u64::from(bdf) * PAGE_SIZE_4K) == Some(0xb001_0000)
        })
    }) {
        return Err("embedded guest requires an IVSHMEM PCI function at 0xb0010000");
    }
    Ok(())
}

fn can1_pio(vm: &VmConfig) -> bool {
    let [dev] = vm.passthrough_devices.as_slice() else {
        return false;
    };
    vm.id == 1
        && vm.vcpu_count == 1
        && vm.vcpu_affinity == [2]
        && dev.compatible == "rockchip,can-2.0"
        && dev.irqs == [CAN1_IRQ]
        && dev.sys_reg_acls.is_empty()
        && matches!(dev.mmio_regions.as_slice(), [region] if
            region.host_pa == CAN1_BASE && region.guest_ipa == CAN1_BASE
            && region.size == PAGE_SIZE_4K && region.attr == MemAttr::Device && !region.read_only)
}

impl KernelProfile {
    /// Exclusive upper bound of RAM accessible through the EL2 identity map.
    pub const fn el2_ram_end(self) -> u64 {
        match self {
            Self::QemuSmoke => EL2_RAM_START + 0x2000_0000,
            _ => EL2_RAM_START + 0x4000_0000,
        }
    }

    pub(crate) const fn shared_base(self) -> u64 {
        match self {
            Self::QemuSmoke => SMOKE_SHARED_BASE,
            _ => DUAL_SHARED_BASE,
        }
    }

    // Start PA and byte length of the two initial private banks.
    pub(crate) const fn private_bank(self, id: u16) -> (u64, u64) {
        match (self, id) {
            (Self::QemuSmoke, 0) => (LINUX_RAM_START, SMOKE_RTOS_BASE - LINUX_RAM_START),
            (Self::QemuSmoke, 1) => (SMOKE_RTOS_BASE, SMOKE_SHARED_BASE - SMOKE_RTOS_BASE),
            (_, 0) => (LINUX_RAM_START, DUAL_SHARED_BASE - LINUX_RAM_START),
            (_, 1) => (RTOS_SLOT_BASE, RTOS_SLOT_SIZE),
            _ => unreachable!(),
        }
    }

    /// Additional admission checks after `validate_config`. No current kernel
    /// installs an IOMMU domain or owns the reset path of a DMA-capable device.
    pub fn check_assignments(self, cfg: &HyperSystemConfig) -> Result<(), &'static str> {
        let can = matches!(self, Self::Rk3588Qualification | Self::Rk3588Workloads);
        let [linux, rtos] = cfg.vms.as_slice() else {
            return Err("expected two boot partitions");
        };
        if linux.id != 0 || rtos.id != 1 {
            return Err("unexpected boot partition order");
        }
        let is_ram = |start, size, read_only: bool| {
            cfg.platform.ram_regions.iter().any(|bank| {
                bank.host_end()
                    .is_some_and(|end| within(start, size, bank.host_pa, end))
            }) && !cfg.platform.ram_regions.iter().any(|bank| {
                (bank.attr == MemAttr::Device || (!read_only && bank.read_only))
                    && bank.host_pa < start + size
                    && start < bank.host_pa.saturating_add(bank.size)
            })
        };
        if matches!(self, Self::QemuSmoke | Self::Rk3588Smoke) {
            check_smoke_guest(cfg, linux)?;
        } else {
            if cfg.platform.cpu_count < 4
                || linux.vcpu_affinity != [0, 1]
                || rtos.vcpu_affinity != [2]
            {
                return Err("dual OS requires CPUs 0 and 1 for Linux and 2 and 3 for RTOS slots");
            }
            // lifecycle::prepare clears an entire slot, including the one
            // on CPU 3 that has no initial VM in the boot configuration.
            for start in [RTOS_SLOT_BASE, RTOS_SLOT_BASE + RTOS_SLOT_SIZE] {
                if !is_ram(start, RTOS_SLOT_SIZE, false)
                    || cfg.hypervisor_reserved_ram.iter().any(|r| {
                        r.host_pa < start + RTOS_SLOT_SIZE
                            && r.host_pa.saturating_add(r.size) > start
                    })
                {
                    return Err(
                        "dual OS requires two complete writable RTOS slots outside EL2 RAM",
                    );
                }
            }
            let l = &linux.os_images;
            let r = &rtos.os_images;
            let ramdisk_ok = if self == Self::Rk3588Workloads {
                l.ramdisk_load_pa == MODEL_RAM_BASE
                    && l.ramdisk_entry_ipa == MODEL_RAM_BASE
                    && l.ramdisk_size == MODEL_INITRD_CAPACITY
                    && private_payload(linux, MODEL_RAM_BASE, MODEL_RAM_BASE, MODEL_RAM_SIZE)
            } else {
                payload(
                    linux,
                    l.ramdisk_load_pa,
                    l.ramdisk_entry_ipa,
                    l.ramdisk_size,
                )
            };
            if l.kernel_size < 60
                || l.dtb_size < 4
                || r.kernel_size < 4
                || !payload(linux, l.kernel_load_pa, l.kernel_entry_ipa, l.kernel_size)
                || !payload(linux, l.dtb_load_pa, l.dtb_entry_ipa, l.dtb_size)
                || !ramdisk_ok
                || !payload(rtos, r.kernel_load_pa, r.kernel_entry_ipa, r.kernel_size)
            {
                return Err("dual OS payload outside private RAM or inconsistent IPA");
            }
            // The loader writes all three payloads before Linux starts. Each
            // end is bounded by its private RAM bank in the checks above.
            let kernel = l.kernel_load_pa..l.kernel_load_pa + l.kernel_size;
            let dtb = l.dtb_load_pa..l.dtb_load_pa + l.dtb_size;
            let ramdisk = l.ramdisk_load_pa..l.ramdisk_load_pa + l.ramdisk_size;
            for (a, b) in [(&kernel, &dtb), (&kernel, &ramdisk), (&dtb, &ramdisk)] {
                if a.start < b.end && b.start < a.end {
                    return Err("overlapping Linux boot payload reservations");
                }
            }
        }
        for vm in &cfg.vms {
            if !vm.pci_devices.is_empty() || !vm.extra_irqs.is_empty() {
                return Err("unassigned physical PCI device or interrupt");
            }
            if can && vm.id == 1 {
                if !can1_pio(vm) {
                    return Err("qualification requires exclusive CAN1 PIO on CPU 2");
                }
            } else if !vm.passthrough_devices.is_empty() {
                return Err("device passthrough requires an EL2-owned IOMMU domain");
            }

            // Bound the output PA independently of the configured memory type
            // and RAM inventory. Keep EL2, the snapshot and spare RTOS slot private.
            let (low, len) = self.private_bank(vm.id);
            for region in &vm.memory {
                let (pa, size) = (region.host_pa, region.size);
                let model_ram = self == Self::Rk3588Workloads
                    && vm.id == 0
                    && within(pa, size, MODEL_RAM_BASE, MODEL_RAM_BASE + MODEL_RAM_SIZE);
                if region.attr == MemAttr::Device
                    || !is_ram(pa, size, region.read_only)
                    || !(within(pa, size, low, low + len) || model_ram)
                {
                    return Err("guest memory outside its private RAM window");
                }
            }
        }

        let shared = self.shared_base();
        for channel in &cfg.ivshmem_channels {
            if !within(
                channel.phys_addr,
                channel.size,
                shared,
                shared + SHARED_SIZE,
            ) || !is_ram(channel.phys_addr, channel.size, false)
            {
                return Err("IVSHMEM outside the shared RAM window");
            }
        }
        Ok(())
    }
}
