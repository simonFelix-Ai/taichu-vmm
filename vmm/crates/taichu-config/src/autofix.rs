// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

use crate::scenarios::{compute_free_ram_spans, find_aligned_span, subtract_span};
use crate::schema::{
    format_bdf, parse_bdf, GicVersion, HyperSystemConfig, IvshmemChannelConfig, MemAttr,
    MemoryRegion, SysRegAcl, ValidationReport, VirtioDeviceConfig, VmOsImages, GIC_MAX_INTID,
    GIC_PPI_BASE, GIC_SPI_BASE, PAGE_SIZE_4K, STAGE2_ADDRESS_LIMIT,
};
use crate::validator::validate_config;

/// Summary of automatic conflict resolutions performed by [`auto_fix_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct AutoFixReport {
    pub fixed_count: usize,
    pub actions: Vec<String>,
    pub validation_after: ValidationReport,
}

#[inline]
fn align_up_checked(val: u64, align: u64) -> Option<u64> {
    debug_assert!(align.is_power_of_two());
    val.checked_add(align - 1).map(|v| v & !(align - 1))
}

#[inline]
fn align_up_4k_checked(val: u64) -> Option<u64> {
    align_up_checked(val, PAGE_SIZE_4K)
}

#[inline]
fn align_down_4k(val: u64) -> u64 {
    val & !(PAGE_SIZE_4K - 1)
}

#[inline]
fn overlaps(a_start: u64, a_end: u64, b_start: u64, b_end: u64) -> bool {
    a_start < b_end && b_start < a_end
}

fn fits_stage2(start: u64, size: u64) -> bool {
    start
        .checked_add(size)
        .is_some_and(|end| end <= STAGE2_ADDRESS_LIMIT)
}

/// Find an aligned gap when no declared RAM bank fits the allocation.
fn find_non_overlapping_addr(
    occupied: &[(u64, u64)],
    start_hint: u64,
    size: u64,
    align: u64,
) -> Option<u64> {
    let mut sorted: Vec<(u64, u64)> = occupied.to_vec();
    sorted.sort_unstable();

    let search_from = |mut cand: u64| -> Option<u64> {
        loop {
            let end = cand.checked_add(size)?;
            let mut advanced = false;
            for &(s, e) in &sorted {
                if s >= end {
                    break;
                }
                if overlaps(cand, end, s, e) {
                    cand = align_up_checked(e, align)?;
                    advanced = true;
                    break;
                }
            }
            if !advanced {
                return Some(cand);
            }
        }
    };

    let hint = start_hint & !(align - 1);
    if let Some(addr) = search_from(hint) {
        return Some(addr);
    }
    if hint != align {
        return search_from(align);
    }
    None
}

/// Automatically resolves alignment, PA/IPA overlap, CPU core exclusivity, physical IRQ,
/// passthrough MMIO, IVSHMEM, BDF, and CRU/PMUCRU ACL conflicts in-place, then re-validates.
pub fn auto_fix_config(cfg: &mut HyperSystemConfig) -> AutoFixReport {
    let mut actions = Vec::new();

    // 0. Ensure valid platform basics (CPUs, RAM, GIC, Timer, UART, SMMU, PCI, vdev_bus)
    fix_platform_basics(cfg, &mut actions);

    // 1. Unique VM names & IDs & priority bounds
    fix_vm_identities(cfg, &mut actions);

    // 2. Align all regions (hypervisor reserved, VM RAM, MMIO, IVSHMEM) to 4 KiB & guard overflows
    fix_alignments(cfg, &mut actions);

    // 3. Fix CPU affinity count mismatches, out-of-range cores, and cross-VM collisions
    fix_cpus(cfg, &mut actions);

    // 4. Resolve membership and register windows before placing shared memory.
    fix_ivshmem_and_bdfs(cfg, &mut actions);
    fix_sys_reg_acls(cfg, &mut actions);

    // 5. Relocate overlapping PA regions (hypervisor reserved + VM RAM + explicit IVSHMEM)
    let original_bases: Vec<Vec<_>> = cfg
        .vms
        .iter()
        .map(|vm| vm.memory.iter().map(|r| (r.host_pa, r.guest_ipa)).collect())
        .collect();
    let mut occupied = fix_physical_memory(cfg, &mut actions);

    // 6. Fix passthrough MMIO PA overlaps across VMs
    fix_passthrough_mmio(cfg, &mut occupied, &mut actions);

    // 7. Fix intra-VM guest IPA overlaps (RAM, MMIO, VirtIO and IVSHMEM).
    fix_guest_ipas(cfg, &mut actions);
    for (vm, bases) in cfg.vms.iter_mut().zip(original_bases) {
        relocate_images(&mut vm.os_images, &vm.memory, &bases);
    }

    // 8. Reassign invalid/conflicting physical SPI IRQs
    fix_irqs(cfg, &mut actions);
    fix_virtio_irqs(cfg, &mut actions);

    let validation_after = validate_config(cfg);
    AutoFixReport {
        fixed_count: actions.len(),
        actions,
        validation_after,
    }
}

fn fix_range_overflow(
    base: &mut u64,
    size: &mut u64,
    default_base: u64,
    default_size: u64,
    label: &str,
    actions: &mut Vec<String>,
) {
    if *size > 0 && base.checked_add(*size).is_none() {
        let clamped = align_down_4k(u64::MAX - *base);
        if clamped >= PAGE_SIZE_4K {
            actions.push(format!(
                "Clamped overflowing '{label}' size 0x{:x} -> 0x{clamped:x}",
                *size
            ));
            *size = clamped;
        } else {
            actions.push(format!(
                "Reset overflowing '{label}' (0x{:x}, 0x{:x}) -> (0x{default_base:x}, 0x{default_size:x})",
                *base, *size
            ));
            *base = default_base;
            *size = default_size;
        }
    }
}

fn fix_platform_basics(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    let p = &mut cfg.platform;
    if p.cpu_count == 0 {
        p.cpu_count = 1;
        actions.push("Set platform.cpu_count from 0 to 1".to_string());
    }

    for (idx, ram) in p.ram_regions.iter_mut().enumerate() {
        if ram.size == 0 {
            ram.size = 0x0400_0000;
            actions.push(format!(
                "Set zero-sized platform.ram_regions[{idx}] size to 64 MiB"
            ));
        }
        fix_range_overflow(
            &mut ram.host_pa,
            &mut ram.size,
            0x4000_0000,
            0x4000_0000,
            &format!("platform.ram_regions[{idx}]"),
            actions,
        );
    }

    let gic = &mut p.gic;
    if gic.gicd_base == 0 || gic.gicd_size == 0 {
        if gic.gicd_base == 0 {
            gic.gicd_base = 0x0800_0000;
        }
        if gic.gicd_size == 0 {
            gic.gicd_size = 0x1_0000;
        }
        actions.push(format!(
            "Populated missing GICD range (0x{:x}, 0x{:x})",
            gic.gicd_base, gic.gicd_size
        ));
    }
    if matches!(gic.version, GicVersion::V3 | GicVersion::V4)
        && (gic.gicr_base == 0 || gic.gicr_size == 0)
    {
        if gic.gicr_base == 0 {
            gic.gicr_base = 0x080a_0000;
        }
        if gic.gicr_size == 0 {
            gic.gicr_size = 0xf6_0000;
        }
        actions.push(format!(
            "Populated missing GICv3 GICR range (0x{:x}, 0x{:x})",
            gic.gicr_base, gic.gicr_size
        ));
    }
    fix_range_overflow(
        &mut gic.gicd_base,
        &mut gic.gicd_size,
        0x0800_0000,
        0x1_0000,
        "platform.gic.gicd",
        actions,
    );
    fix_range_overflow(
        &mut gic.gicr_base,
        &mut gic.gicr_size,
        0x080a_0000,
        0xf6_0000,
        "platform.gic.gicr",
        actions,
    );
    fix_range_overflow(
        &mut gic.gits_base,
        &mut gic.gits_size,
        0x0808_0000,
        0x2_0000,
        "platform.gic.gits",
        actions,
    );
    fix_range_overflow(
        &mut gic.gicc_base,
        &mut gic.gicc_size,
        0x0142_0000,
        0x2_0000,
        "platform.gic.gicc",
        actions,
    );
    fix_range_overflow(
        &mut gic.gich_base,
        &mut gic.gich_size,
        0x0144_0000,
        0x2_0000,
        "platform.gic.gich",
        actions,
    );
    fix_range_overflow(
        &mut gic.gicv_base,
        &mut gic.gicv_size,
        0x0146_0000,
        0x2_0000,
        "platform.gic.gicv",
        actions,
    );

    if gic.max_spi_irq > GIC_MAX_INTID {
        gic.max_spi_irq = GIC_MAX_INTID;
        actions.push(format!(
            "Clamped platform.gic.max_spi_irq to {GIC_MAX_INTID}"
        ));
    } else if gic.max_spi_irq < GIC_SPI_BASE {
        let old = gic.max_spi_irq;
        gic.max_spi_irq = 255;
        actions.push(format!(
            "Raised platform.gic.max_spi_irq from {old} to 255 (>= {GIC_SPI_BASE})"
        ));
    }

    if !(GIC_PPI_BASE..GIC_SPI_BASE).contains(&gic.maintenance_irq) {
        let old = gic.maintenance_irq;
        gic.maintenance_irq = 25;
        actions.push(format!(
            "Reset invalid platform.gic.maintenance_irq {old} -> 25"
        ));
    }

    for (field, slot, default_ppi) in [
        ("phys_secure", &mut p.timer.phys_secure, 29u32),
        ("phys_nonsecure", &mut p.timer.phys_nonsecure, 30u32),
        ("virt", &mut p.timer.virt, 27u32),
        ("hyp", &mut p.timer.hyp, 26u32),
    ] {
        if !(GIC_PPI_BASE..GIC_SPI_BASE).contains(slot) {
            let old = *slot;
            *slot = default_ppi;
            actions.push(format!(
                "Reset invalid platform.timer.{field} PPI {old} -> {default_ppi}"
            ));
        }
    }

    fix_range_overflow(
        &mut p.uart.base_addr,
        &mut p.uart.size,
        0x0900_0000,
        PAGE_SIZE_4K,
        "platform.uart",
        actions,
    );

    if let Some(smmu) = &mut p.smmu {
        if smmu.size == 0 {
            smmu.size = 0x2_0000;
            actions.push("Set zero-sized platform.smmu size to 0x20000".to_string());
        }
        fix_range_overflow(
            &mut smmu.base_addr,
            &mut smmu.size,
            0x0905_0000,
            0x2_0000,
            "platform.smmu",
            actions,
        );
    }

    for (idx, pr) in p.pci_ranges.iter_mut().enumerate() {
        if pr.bus_start > pr.bus_end {
            core::mem::swap(&mut pr.bus_start, &mut pr.bus_end);
            actions.push(format!(
                "Swapped inverted PCI bus range on platform.pci_ranges[{idx}] to {}..={}",
                pr.bus_start, pr.bus_end
            ));
        }
        fix_range_overflow(
            &mut pr.cfg_base,
            &mut pr.cfg_size,
            0x3_c080_0000,
            0x40_0000,
            &format!("platform.pci_ranges[{idx}].cfg"),
            actions,
        );
        fix_range_overflow(
            &mut pr.apb_base,
            &mut pr.apb_size,
            0xfe28_0000,
            0x1_0000,
            &format!("platform.pci_ranges[{idx}].apb"),
            actions,
        );
        for (bar_idx, bar) in pr.bar_spaces.iter_mut().enumerate() {
            if bar.size == 0 {
                bar.size = PAGE_SIZE_4K;
                actions.push(format!(
                    "Set zero-sized PCI BAR platform.pci_ranges[{idx}].bar_spaces[{bar_idx}] to 4 KiB"
                ));
            }
            fix_range_overflow(
                &mut bar.host_pa,
                &mut bar.size,
                0x3_8000_0000,
                0x10_0000,
                &format!("platform.pci_ranges[{idx}].bar_spaces[{bar_idx}]"),
                actions,
            );
        }
    }

    fix_range_overflow(
        &mut p.vdev_bus_base,
        &mut p.vdev_bus_size,
        0x50_0000_0000,
        0x1_0000_0000,
        "platform.vdev_bus",
        actions,
    );
}

fn reserve_name(names: &mut BTreeSet<String>, base: String) -> String {
    let mut name = base.clone();
    let mut suffix = 0;
    while !names.insert(name.clone()) {
        suffix += 1;
        name = format!("{base}-{suffix}");
    }
    name
}

fn fix_vm_identities(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    // Do not consume a later VM's valid ID to repair an earlier invalid one.
    let assigned: BTreeSet<_> = cfg.vms.iter().map(|vm| vm.id).collect();
    let mut available = (0..u16::MAX).filter(|id| !assigned.contains(id));
    let mut seen_ids = BTreeSet::new();
    let mut seen_names = BTreeSet::new();
    // Generated names must not take ownership of a later VM's channels or
    // accidentally match a stale reference left behind by a removed VM.
    let mut reserved_names = cfg
        .vms
        .iter()
        .map(|vm| vm.name.clone())
        .chain(
            cfg.ivshmem_channels
                .iter()
                .flat_map(|ch| ch.peers.iter().map(|p| p.vm_name.clone())),
        )
        .collect();
    for idx in 0..cfg.vms.len() {
        if cfg.vms[idx].name.trim().is_empty() || !seen_names.insert(cfg.vms[idx].name.clone()) {
            let new_name = reserve_name(&mut reserved_names, format!("vm-{idx}-fixed"));
            let old = cfg.vms[idx].name.clone();
            cfg.vms[idx].name = new_name.clone();
            seen_names.insert(new_name.clone());
            actions.push(format!("Renamed VM[{idx}] '{old}' -> '{new_name}'"));
        }
        if cfg.vms[idx].id == u16::MAX || !seen_ids.insert(cfg.vms[idx].id) {
            let old_id = cfg.vms[idx].id;
            if let Some(next_id) = available.next() {
                cfg.vms[idx].id = next_id;
                actions.push(format!(
                    "Reassigned invalid or duplicate VM '{}' id {old_id} -> {next_id}",
                    cfg.vms[idx].name
                ));
            }
        }
        if cfg.vms[idx].priority >= 255 {
            cfg.vms[idx].priority = 254;
            actions.push(format!(
                "Clamped VM '{}' priority to 254 (255 reserved for idle)",
                cfg.vms[idx].name
            ));
        }
    }
}

fn align_region(reg: &mut MemoryRegion, label: &str, actions: &mut Vec<String>) {
    if reg.size == 0 {
        reg.size = PAGE_SIZE_4K;
        actions.push(format!("Set zero-sized region '{label}' size to 4 KiB"));
    } else if reg.size % PAGE_SIZE_4K != 0 {
        let aligned = align_up_4k_checked(reg.size).unwrap_or_else(|| align_down_4k(reg.size));
        actions.push(format!(
            "Aligned '{label}' size 0x{:x} -> 0x{aligned:x}",
            reg.size
        ));
        reg.size = aligned;
    }
    if reg.host_pa % PAGE_SIZE_4K != 0 {
        let aligned = align_down_4k(reg.host_pa);
        actions.push(format!(
            "Aligned '{label}' host_pa 0x{:x} -> 0x{aligned:x}",
            reg.host_pa
        ));
        reg.host_pa = aligned;
    }
    if reg.guest_ipa % PAGE_SIZE_4K != 0 {
        let aligned = align_down_4k(reg.guest_ipa);
        actions.push(format!(
            "Aligned '{label}' guest_ipa 0x{:x} -> 0x{aligned:x}",
            reg.guest_ipa
        ));
        reg.guest_ipa = aligned;
    }
    // Guard against u64 overflow in host_pa + size or guest_ipa + size.
    if reg.host_end().is_none() {
        let old_pa = reg.host_pa;
        let old_sz = reg.size;
        if reg.size <= (u64::MAX / 2) {
            reg.host_pa = 0x4000_0000;
            actions.push(format!(
                "Reset overflowing '{label}' host_pa 0x{old_pa:x} -> 0x{:x}",
                reg.host_pa
            ));
        } else {
            reg.size = PAGE_SIZE_4K;
            if reg.host_end().is_none() {
                reg.host_pa = 0x4000_0000;
            }
            actions.push(format!(
                "Clamped overflowing '{label}' size 0x{old_sz:x} -> 0x{:x} (host_pa=0x{:x})",
                reg.size, reg.host_pa
            ));
        }
    }
    if reg.guest_end().is_none() {
        let old_ipa = reg.guest_ipa;
        let old_sz = reg.size;
        if reg.size <= (u64::MAX / 2) {
            reg.guest_ipa = 0x4000_0000;
            actions.push(format!(
                "Reset overflowing '{label}' guest_ipa 0x{old_ipa:x} -> 0x{:x}",
                reg.guest_ipa
            ));
        } else {
            reg.size = PAGE_SIZE_4K;
            if reg.guest_end().is_none() {
                reg.guest_ipa = 0x4000_0000;
            }
            actions.push(format!(
                "Clamped overflowing '{label}' size 0x{old_sz:x} -> 0x{:x} (guest_ipa=0x{:x})",
                reg.size, reg.guest_ipa
            ));
        }
    }
}

fn fix_alignments(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    for (i, reg) in cfg.hypervisor_reserved_ram.iter_mut().enumerate() {
        let lbl = format!("hypervisor_reserved_ram[{i}]");
        align_region(reg, &lbl, actions);
    }
    for vm in &mut cfg.vms {
        let vm_name = vm.name.clone();
        for reg in &mut vm.memory {
            let lbl = format!("{vm_name}:{}", reg.name);
            align_region(reg, &lbl, actions);
        }
        for dev in &mut vm.passthrough_devices {
            for mmio in &mut dev.mmio_regions {
                // Never replace an out-of-range physical device with a
                // different page, even when the range also overflows u64.
                if !fits_stage2(mmio.host_pa, mmio.size) {
                    continue;
                }
                let lbl = format!("{vm_name}:{}:{}", dev.name, mmio.name);
                align_region(mmio, &lbl, actions);
            }
        }
    }
    for ch in &mut cfg.ivshmem_channels {
        if ch.size == 0 {
            ch.size = PAGE_SIZE_4K;
            actions.push(format!("Set IVSHMEM '{}' size to 4 KiB", ch.name));
        } else if ch.size % PAGE_SIZE_4K != 0 {
            let aligned = align_up_4k_checked(ch.size).unwrap_or_else(|| align_down_4k(ch.size));
            actions.push(format!(
                "Aligned IVSHMEM '{}' size 0x{:x} -> 0x{aligned:x}",
                ch.name, ch.size
            ));
            ch.size = aligned;
        }
        if ch.phys_addr != 0 && ch.phys_addr.checked_add(ch.size).is_none() {
            let old_pa = ch.phys_addr;
            let old_sz = ch.size;
            if ch.size > (u64::MAX / 2) {
                ch.size = PAGE_SIZE_4K;
            }
            ch.phys_addr = 0; // auto-placed or relocated cleanly
            actions.push(format!(
                "Cleared overflowing IVSHMEM '{}' range (0x{old_pa:x}, 0x{old_sz:x}) -> (0x0, 0x{:x})",
                ch.name, ch.size
            ));
        }
    }
}

fn fix_cpus(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    let total_cores = cfg.platform.cpu_count;
    let mut used_exclusive = BTreeSet::<u32>::new();

    // Replacing a bad pin in an early VM must not displace a valid pin
    // in a later VM. Prefer unused cores, then cores requested for sharing.
    let mut dedicated = BTreeSet::new();
    let mut shared = BTreeSet::new();
    for vm in &cfg.vms {
        let reserved = if vm.exclusive_cpus {
            &mut dedicated
        } else {
            &mut shared
        };
        reserved.extend(
            vm.vcpu_affinity
                .iter()
                .take(vm.vcpu_count.clamp(1, total_cores) as usize)
                .copied(),
        );
    }

    // Keep the VM order in the configuration, but reserve dedicated cores first.
    let mut by_exclusivity: Vec<_> = cfg.vms.iter_mut().collect();
    by_exclusivity.sort_by_key(|vm| !vm.exclusive_cpus);
    for vm in by_exclusivity {
        if vm.vcpu_count == 0 {
            vm.vcpu_count = 1;
            actions.push(format!("Set VM '{}' vcpu_count from 0 to 1", vm.name));
        } else if vm.vcpu_count > total_cores {
            let old = vm.vcpu_count;
            vm.vcpu_count = total_cores;
            actions.push(format!(
                "Clamped VM '{}' vcpu_count from {old} to {total_cores} physical cores",
                vm.name
            ));
        }

        let mut new_aff = Vec::with_capacity(vm.vcpu_count as usize);
        let mut local_used = BTreeSet::<u32>::new();
        // When sharing is unavoidable, retain valid affinities so unrelated
        // dedicated VMs do not also lose their exclusivity.
        let must_share = !vm.exclusive_cpus
            && vm.vcpu_count as usize > total_cores as usize - used_exclusive.len();
        let preferred: BTreeSet<_> = vm
            .vcpu_affinity
            .iter()
            .take(vm.vcpu_count as usize)
            .copied()
            .filter(|c| *c < total_cores && (must_share || !used_exclusive.contains(c)))
            .collect();

        for i in 0..(vm.vcpu_count as usize) {
            let orig = vm.vcpu_affinity.get(i).copied();
            let valid_orig = orig.filter(|c| preferred.contains(c) && !local_used.contains(c));

            if let Some(c) = valid_orig {
                local_used.insert(c);
                if vm.exclusive_cpus {
                    used_exclusive.insert(c);
                }
                new_aff.push(c);
                continue;
            }
            let find_free = |avoid_shared| {
                (0..total_cores).find(|c| {
                    !(local_used.contains(c)
                        || used_exclusive.contains(c)
                        || preferred.contains(c)
                        || dedicated.contains(c)
                        || avoid_shared && shared.contains(c))
                })
            };
            if let Some(free_c) = find_free(vm.exclusive_cpus).or_else(|| find_free(false)) {
                local_used.insert(free_c);
                if vm.exclusive_cpus {
                    used_exclusive.insert(free_c);
                }
                new_aff.push(free_c);
                actions.push(format!(
                    "Reassigned VM '{}' vCPU {i} core {:?} -> free core {free_c}",
                    vm.name, orig
                ));
            } else if let Some(shared_c) =
                (0..total_cores).find(|c| !local_used.contains(c) && !preferred.contains(c))
            {
                vm.exclusive_cpus = false;
                local_used.insert(shared_c);
                new_aff.push(shared_c);
                actions.push(format!(
                    "Assigned VM '{}' vCPU {i} to shared core {shared_c} (exclusive_cpus=false)",
                    vm.name
                ));
            } else {
                vm.vcpu_count = new_aff.len().max(1) as u32;
                actions.push(format!(
                    "Clamped VM '{}' vcpu_count to {} to fit {total_cores} physical cores",
                    vm.name, vm.vcpu_count
                ));
                break;
            }
        }

        if vm.vcpu_affinity != new_aff {
            if vm.vcpu_affinity.len() != new_aff.len() {
                actions.push(format!(
                    "Synchronized VM '{}' vcpu_affinity length to vcpu_count={}",
                    vm.name, vm.vcpu_count
                ));
            }
            vm.vcpu_affinity = new_aff;
        }
    }

    // Ensure no previously exclusive VM collides with a newly non-exclusive VM on the same core
    let mut core_is_shared = BTreeSet::<u32>::new();
    let mut seen_any = BTreeSet::<u32>::new();
    for vm in &cfg.vms {
        for &c in &vm.vcpu_affinity {
            if !seen_any.insert(c) {
                core_is_shared.insert(c);
            }
        }
    }
    for vm in &mut cfg.vms {
        if vm.exclusive_cpus && vm.vcpu_affinity.iter().any(|c| core_is_shared.contains(c)) {
            vm.exclusive_cpus = false;
            actions.push(format!(
                "Disabled exclusive_cpus on VM '{}' due to shared physical core",
                vm.name
            ));
        }
    }
}

fn place_non_overlapping(
    occupied: &mut Vec<(u64, u64)>,
    free_ram: Option<&mut Vec<(u64, u64)>>,
    preferred_align: u64,
    start_hint: u64,
    size: u64,
) -> Option<u64> {
    let start = free_ram
        .as_deref()
        .and_then(|free| {
            find_aligned_span(free, size, preferred_align)
                .or_else(|| find_aligned_span(free, size, PAGE_SIZE_4K))
        })
        .or_else(|| {
            // Repair out-of-range RAM only inside an available bank.
            if free_ram.is_some() && !fits_stage2(start_hint, size) {
                return None;
            }
            find_non_overlapping_addr(occupied, start_hint, size, PAGE_SIZE_4K)
                .filter(|&pa| free_ram.is_none() || fits_stage2(pa, size))
        })?;
    let end = start.checked_add(size)?;
    occupied.push((start, end));
    // A fallback outside the declared banks may still cover part of a bank.
    if let Some(free) = free_ram {
        subtract_span(free, start, end);
    }
    Some(start)
}

fn in_platform_ram(banks: &[MemoryRegion], region: &MemoryRegion) -> bool {
    region.host_end().is_some_and(|end| {
        end <= STAGE2_ADDRESS_LIMIT
            && (banks.is_empty()
                || banks.iter().any(|ram| {
                    ram.host_end()
                        .is_some_and(|re| region.host_pa >= ram.host_pa && end <= re)
                }))
    })
}

// Reserve first owners before looking for replacement addresses. Relocating
// an earlier conflict must not trigger a chain of moves through later VMs or
// explicit IVSHMEM channels. Existing RAM/device aliases need manual review.
fn physical_reservations(cfg: &HyperSystemConfig) -> Vec<(u64, u64)> {
    let mut occupied: Vec<_> = cfg
        .vms
        .iter()
        .flat_map(|vm| &vm.passthrough_devices)
        .flat_map(|dev| &dev.mmio_regions)
        .filter_map(|m| Some((m.host_pa, m.host_end()?)))
        .collect();
    let mmio_count = occupied.len();
    let mut reserve = |start: u64, size: u64| {
        if let Some(end) = start.checked_add(size) {
            if !occupied[mmio_count..]
                .iter()
                .any(|&(s, e)| overlaps(start, end, s, e))
            {
                occupied.push((start, end));
            }
        }
    };
    for reg in &cfg.hypervisor_reserved_ram {
        reserve(reg.host_pa, reg.size);
    }
    for reg in cfg.vms.iter().flat_map(|vm| &vm.memory) {
        if in_platform_ram(&cfg.platform.ram_regions, reg) {
            reserve(reg.host_pa, reg.size);
        }
    }
    for ch in &cfg.ivshmem_channels {
        if ch.phys_addr != 0 && ch.phys_addr % ch.bar2_alignment() == 0 {
            reserve(ch.phys_addr, ch.size);
        }
    }
    // The loader may stage payloads outside the guest's final RAM. Block
    // their full extents, even if a different reservation covers part of
    // one. Direct loads move with the containing region in relocate_images.
    for vm in &cfg.vms {
        let img = &vm.os_images;
        for (pa, ipa, size) in [
            (img.kernel_load_pa, img.kernel_entry_ipa, img.kernel_size),
            (img.dtb_load_pa, img.dtb_entry_ipa, img.dtb_size),
            (img.ramdisk_load_pa, img.ramdisk_entry_ipa, img.ramdisk_size),
        ] {
            if pa == 0 || size == 0 {
                continue;
            }
            let direct = vm.memory.iter().any(|reg| {
                pa.checked_sub(reg.host_pa).is_some_and(|offset| {
                    reg.guest_ipa.checked_add(offset) == Some(ipa)
                        && offset.checked_add(size).is_some_and(|end| end <= reg.size)
                })
            });
            if !direct {
                occupied.push((pa, pa.saturating_add(size)));
            }
        }
    }
    occupied
}

fn fix_physical_memory(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) -> Vec<(u64, u64)> {
    // Search the full list for new placements. Check original addresses
    // against only the owners processed so far (after the reservations).
    let mut occupied = physical_reservations(cfg);
    let ram_start = occupied.len();

    // First resolve any internal overlaps among hypervisor_reserved_ram regions.
    for (idx, reg) in cfg.hypervisor_reserved_ram.iter_mut().enumerate() {
        let has_conflict = match reg.host_end() {
            Some(end) => occupied[ram_start..]
                .iter()
                .any(|&(s, e)| overlaps(reg.host_pa, end, s, e)),
            None => true,
        };
        if has_conflict {
            let old_pa = reg.host_pa;
            let Some(new_pa) =
                place_non_overlapping(&mut occupied, None, PAGE_SIZE_4K, old_pa, reg.size)
            else {
                continue;
            };
            reg.host_pa = new_pa;
            actions.push(format!(
                "Relocated overlapping hypervisor_reserved_ram[{idx}] '{}' host_pa 0x{old_pa:x} -> 0x{new_pa:x}",
                reg.name
            ));
        } else if let Some(end) = reg.host_end() {
            occupied.push((reg.host_pa, end));
        }
    }

    let mut free_ram =
        compute_free_ram_spans(&cfg.platform.ram_regions, &cfg.hypervisor_reserved_ram);
    // If the board includes ROM or device windows, searching beyond the
    // writable spans could turn one of those windows into private RAM.
    let restricted_banks = cfg
        .platform
        .ram_regions
        .iter()
        .any(|bank| bank.read_only || bank.attr == MemAttr::Device);
    for &(start, end) in &occupied[..ram_start] {
        subtract_span(&mut free_ram, start, end);
    }

    for vm in &mut cfg.vms {
        for reg in &mut vm.memory {
            let pa_end = reg.host_end();
            let has_pa_conflict = match pa_end {
                Some(end) => occupied[ram_start..]
                    .iter()
                    .any(|&(s, e)| overlaps(reg.host_pa, end, s, e)),
                None => true,
            };
            let in_platform = in_platform_ram(&cfg.platform.ram_regions, reg);

            if !has_pa_conflict && in_platform {
                let end = pa_end.unwrap();
                occupied.push((reg.host_pa, end));
                subtract_span(&mut free_ram, reg.host_pa, end);
            } else {
                let old_pa = reg.host_pa;
                if restricted_banks
                    && find_aligned_span(&free_ram, reg.size, PAGE_SIZE_4K).is_none()
                {
                    continue;
                }
                let Some(new_pa) = place_non_overlapping(
                    &mut occupied,
                    Some(&mut free_ram),
                    0x0020_0000,
                    old_pa,
                    reg.size,
                ) else {
                    continue;
                };
                if old_pa == new_pa {
                    continue;
                }
                actions.push(format!(
                    "Relocated VM '{}' RAM '{}' host_pa 0x{old_pa:x} -> 0x{new_pa:x} (size=0x{:x})",
                    vm.name, reg.name, reg.size
                ));
                if reg.guest_ipa != new_pa {
                    vm.one_to_one_map = false;
                }
                reg.host_pa = new_pa;
            }
        }
    }

    if cfg.ivshmem_channels.is_empty() {
        return occupied;
    }
    // Start with each VM's fixed devices, then reserve each assigned BAR2
    // only in the address spaces of its peers.
    let mut windows: Vec<_> = cfg
        .vms
        .iter()
        .map(|vm| {
            let ranges = vm
                .fixed_mmio_windows(
                    &cfg.platform,
                    &cfg.ivshmem_channels,
                    &cfg.default_sys_reg_acl,
                )
                .map(|(_, start, size)| (start, start.saturating_add(size)))
                .collect::<Vec<_>>();
            (vm.name.as_str(), ranges)
        })
        .collect();
    let mut channels = cfg.ivshmem_channels.iter_mut();
    while let Some(ch) = channels.next() {
        let old_pa = ch.phys_addr;
        if old_pa == 0 {
            continue;
        }
        // The allocator searches for physical backing of length ch.size.
        // To also fit BAR2, its end must stay at least `padding` bytes below
        // the next guest window and the exclusive address-space limit.
        let padding = ch.bar2_window_size() - ch.size;
        let guest_blocks = windows
            .iter()
            .filter(|(name, _)| ch.has_peer(name))
            .flat_map(|(_, ranges)| ranges)
            .map(|&(start, end)| (start.saturating_sub(padding), end))
            .chain((!ch.peers.is_empty()).then_some((STAGE2_ADDRESS_LIMIT - padding, u64::MAX)));
        let alignment = ch.bar2_alignment();
        // An existing BAR has priority over guest RAM and devices. A new
        // backing address must not displace otherwise valid peer mappings.
        let peer_blocks = cfg
            .vms
            .iter()
            .filter(|vm| ch.has_peer(&vm.name))
            .flat_map(|vm| {
                vm.memory
                    .iter()
                    .chain(
                        vm.passthrough_devices
                            .iter()
                            .flat_map(|dev| &dev.mmio_regions),
                    )
                    .map(|r| (r.guest_ipa, r.size))
                    .chain(vm.virtio_devices.iter().enumerate().map(|(i, dev)| {
                        (dev.effective_mmio_base(i), VirtioDeviceConfig::MMIO_SIZE)
                    }))
            })
            .map(|(start, size)| (start.saturating_sub(padding), start.saturating_add(size)));
        let mut pa = old_pa & !(alignment - 1);
        // Rounding down at a bank boundary can leave the original RAM span.
        if pa != old_pa {
            if let Some(&span) = free_ram
                .iter()
                .find(|&&(s, e)| pa < s && s <= old_pa && old_pa < e)
            {
                pa = find_aligned_span(&[span], ch.size, alignment).unwrap_or(0);
            }
        }
        let skip_reserved = if pa == old_pa { ram_start } else { 0 };
        let fits = pa.checked_add(ch.size).is_some_and(|end| {
            // Realignment is a new allocation too. A nearby device or ROM
            // window may be completely enclosed by a writable bank.
            (pa == old_pa
                || !restricted_banks
                || free_ram.iter().any(|&(s, e)| s <= pa && end <= e))
                && occupied[skip_reserved..]
                    .iter()
                    .copied()
                    .chain(guest_blocks.clone())
                    .chain(peer_blocks.clone().filter(|_| pa != old_pa))
                    .all(|(s, e)| !overlaps(pa, end, s, e))
        });
        let out_of_range = !ch.peers.is_empty() && !fits_stage2(old_pa, ch.bar2_window_size());
        if pa == 0 || !fits || out_of_range {
            // Future physical reservations cover backing bytes only. For
            // common peers a replacement also has to skip the BAR padding.
            let later_bars = channels.as_slice().iter().filter_map(|other| {
                if other.phys_addr == 0
                    || other.phys_addr % other.bar2_alignment() != 0
                    || !other.peers.iter().any(|p| ch.has_peer(&p.vm_name))
                {
                    return None;
                }
                Some((
                    other.phys_addr.saturating_sub(padding),
                    other.phys_addr.checked_add(other.bar2_window_size())?,
                ))
            });
            let guest_blocks = guest_blocks.chain(peer_blocks).chain(later_bars);
            let mut available = free_ram.clone();
            subtract_span(&mut available, 0, PAGE_SIZE_4K);
            for (start, end) in guest_blocks.clone() {
                subtract_span(&mut available, start, end);
            }
            let Some(new_pa) = find_aligned_span(&available, ch.size, alignment).or_else(|| {
                if out_of_range || restricted_banks {
                    return None;
                }
                let mut blocked = occupied.clone();
                blocked.push((0, PAGE_SIZE_4K));
                blocked.extend(guest_blocks);
                find_non_overlapping_addr(&blocked, old_pa, ch.size, alignment)
            }) else {
                continue;
            };
            pa = new_pa;
        }
        if pa != old_pa {
            actions.push(format!(
                "Relocated IVSHMEM '{}' phys_addr 0x{old_pa:x} -> 0x{pa:x}",
                ch.name
            ));
            ch.phys_addr = pa;
        }
        let end = pa + ch.size;
        occupied.push((pa, end));
        subtract_span(&mut free_ram, pa, end);
        for (name, ranges) in &mut windows {
            if let Some(window) = ch.peer_ipa_range(name) {
                ranges.push(window);
            }
        }
    }
    occupied
}

fn fix_passthrough_mmio(
    cfg: &mut HyperSystemConfig,
    occupied: &mut Vec<(u64, u64)>,
    actions: &mut Vec<String>,
) {
    let mut seen: Vec<(u64, u64)> = Vec::new();
    for vm in &mut cfg.vms {
        for dev in &mut vm.passthrough_devices {
            for mmio in &mut dev.mmio_regions {
                if !fits_stage2(mmio.host_pa, mmio.size) {
                    continue;
                }
                let has_conflict = match mmio.host_end() {
                    Some(end) => seen.iter().any(|&(s, e)| overlaps(mmio.host_pa, end, s, e)),
                    None => true,
                };
                if has_conflict {
                    let old_pa = mmio.host_pa;
                    let Some(new_pa) =
                        find_non_overlapping_addr(occupied, old_pa, mmio.size, PAGE_SIZE_4K)
                            .filter(|&pa| fits_stage2(pa, mmio.size))
                    else {
                        continue;
                    };
                    occupied.push((new_pa, new_pa + mmio.size));
                    actions.push(format!(
                        "Relocated VM '{}' device '{}' MMIO PA 0x{old_pa:x} -> 0x{new_pa:x}",
                        vm.name, dev.name
                    ));
                    mmio.host_pa = new_pa;
                } else if let Some(end) = mmio.host_end() {
                    seen.push((mmio.host_pa, end));
                }
            }
        }
    }
}

// Resolve against the original mappings once, so a moved entry cannot be
// picked up again by a later relocation. Prefer direct backing for ambiguous IPAs.
fn relocate_images(images: &mut VmOsImages, memory: &[MemoryRegion], bases: &[(u64, u64)]) {
    for (load, entry, size) in [
        (
            &mut images.kernel_load_pa,
            &mut images.kernel_entry_ipa,
            images.kernel_size,
        ),
        (
            &mut images.dtb_load_pa,
            &mut images.dtb_entry_ipa,
            images.dtb_size,
        ),
        (
            &mut images.ramdisk_load_pa,
            &mut images.ramdisk_entry_ipa,
            images.ramdisk_size,
        ),
    ] {
        if size == 0 {
            continue;
        }
        let mapping = memory
            .iter()
            .zip(bases)
            .filter_map(|(reg, &(pa, ipa))| {
                let offset = entry.checked_sub(ipa).filter(|off| *off < reg.size)?;
                let fits = size <= reg.size - offset;
                let direct = fits && pa.checked_add(offset) == Some(*load);
                Some((reg, offset, direct, fits))
            })
            .min_by_key(|&(_, _, direct, fits)| (!direct, !fits));
        if let Some((reg, offset, direct, _)) = mapping {
            *entry = reg.guest_ipa + offset;
            if direct {
                *load = reg.host_pa + offset;
            }
        }
    }
}

fn fix_guest_ipas(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    for vm in &mut cfg.vms {
        let mut occupied: Vec<_> = cfg
            .ivshmem_channels
            .iter()
            .filter_map(|ch| ch.peer_ipa_range(&vm.name))
            .collect();
        occupied.extend(
            vm.fixed_mmio_windows(
                &cfg.platform,
                &cfg.ivshmem_channels,
                &cfg.default_sys_reg_acl,
            )
            .map(|(_, start, size)| (start, start.saturating_add(size))),
        );
        // Reject out-of-range owners as well as replacement candidates.
        // Fixed device windows remain visible to the validator.
        occupied.push((STAGE2_ADDRESS_LIMIT, u64::MAX));
        // First owners keep their IPAs, including later MMIO and VirtIO
        // mappings. Only search for replacements once all have been seen.
        let mut reserve = |start: u64, size: u64| {
            let Some(end) = start.checked_add(size) else {
                return false;
            };
            if occupied.iter().any(|&(s, e)| overlaps(start, end, s, e)) {
                return false;
            }
            occupied.push((start, end));
            true
        };
        let mut regions = Vec::new();
        for reg in &mut vm.memory {
            if !reserve(reg.guest_ipa, reg.size) {
                regions.push((reg, None));
            }
        }
        for dev in &mut vm.passthrough_devices {
            for reg in &mut dev.mmio_regions {
                if !reserve(reg.guest_ipa, reg.size) {
                    regions.push((reg, Some(dev.name.as_str())));
                }
            }
        }
        let mut displaced = Vec::new();
        for (idx, dev) in vm.virtio_devices.iter_mut().enumerate() {
            let base = dev.effective_mmio_base(idx);
            if !reserve(base, VirtioDeviceConfig::MMIO_SIZE) {
                displaced.push((idx, dev, base));
            }
        }

        for (reg, device) in regions {
            let old_ipa = reg.guest_ipa;
            let hint = if device.is_some() {
                old_ipa
            } else {
                reg.host_pa
            };
            let Some(new_ipa) =
                place_non_overlapping(&mut occupied, None, PAGE_SIZE_4K, hint, reg.size)
            else {
                continue;
            };
            let label = match device {
                Some(name) => format!("device '{name}' MMIO"),
                None => format!("RAM '{}'", reg.name),
            };
            actions.push(format!(
                "Relocated VM '{}' {label} guest_ipa 0x{old_ipa:x} -> 0x{new_ipa:x}",
                vm.name
            ));
            reg.guest_ipa = new_ipa;
            vm.one_to_one_map = false;
        }
        for (idx, dev, base) in displaced {
            if let Some(new_base) = place_non_overlapping(
                &mut occupied,
                None,
                PAGE_SIZE_4K,
                VirtioDeviceConfig::default_mmio_base(idx),
                VirtioDeviceConfig::MMIO_SIZE,
            ) {
                dev.mmio_base = Some(new_base);
                actions.push(format!(
                    "Relocated VM '{}' VirtIO '{}' MMIO base 0x{base:x} -> 0x{new_base:x}",
                    vm.name, dev.name
                ));
            }
        }
    }
}

// Reserve valid assignments before choosing replacement SPIs. A board with
// no usable spare line must retain the error, not lose an interrupt or gain
// an unsupported GIC capacity.
fn fix_irqs<'a>(cfg: &'a mut HyperSystemConfig, actions: &mut Vec<String>) {
    let max_irq = cfg.platform.gic.max_spi_irq.min(GIC_MAX_INTID);
    let mut used = BTreeSet::new();
    let mut conflicts = Vec::new();
    let mut reserve = |irqs: &'a mut [u32], mounts: usize, scope: String| {
        for irq in irqs {
            if !(GIC_SPI_BASE..=max_irq).contains(irq) || !used.insert(*irq) {
                conflicts.push((irq, mounts, scope.clone()));
            }
        }
    };

    if cfg.platform.uart.irq != 0 {
        // Every VM with an emulated PL011 uses the same UART IRQ.
        let mounts = cfg
            .vms
            .iter()
            .filter(|vm| vm.virtual_pl011)
            .map(|vm| vm.doorbells(&cfg.ivshmem_channels).count())
            .max()
            .unwrap_or(0);
        reserve(
            core::slice::from_mut(&mut cfg.platform.uart.irq),
            mounts,
            "platform.uart".into(),
        );
    }
    if let Some(smmu) = &mut cfg.platform.smmu {
        reserve(&mut smmu.irqs, 0, "platform.smmu".into());
    }
    for vm in &mut cfg.vms {
        let mounts = vm.doorbells(&cfg.ivshmem_channels).count();
        for dev in &mut vm.passthrough_devices {
            reserve(
                &mut dev.irqs,
                mounts,
                format!("VM '{}' device '{}'", vm.name, dev.name),
            );
        }
        for pci in &mut vm.pci_devices {
            reserve(
                &mut pci.irqs,
                0,
                format!("VM '{}' PCI '{}'", vm.name, pci.bdf),
            );
        }
        reserve(
            &mut vm.extra_irqs,
            mounts,
            format!("VM '{}' extra", vm.name),
        );
    }
    // Every VM's fixed doorbells start at the same SPI. Place the most
    // constrained routes first so a flexible device cannot take their last slot.
    conflicts.sort_by_key(|(_, mounts, _)| core::cmp::Reverse(*mounts));
    for (irq, mounts, scope) in conflicts {
        let fixed =
            IvshmemChannelConfig::doorbell_irq(0)..IvshmemChannelConfig::doorbell_irq(mounts);
        if let Some(new_irq) =
            (GIC_SPI_BASE..=max_irq).find(|i| !fixed.contains(i) && used.insert(*i))
        {
            actions.push(format!("Reassigned {scope} IRQ {irq} -> {new_irq}"));
            *irq = new_irq;
        }
    }
}

fn fix_virtio_irqs(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    let max_irq = cfg.platform.gic.max_spi_irq.min(GIC_MAX_INTID);
    for vm in &mut cfg.vms {
        if vm.virtio_devices.is_empty() {
            continue;
        }
        let mut used: BTreeSet<_> = vm
            .routed_irqs(cfg.platform.uart.irq)
            .chain(vm.doorbells(&cfg.ivshmem_channels).map(|(_, _, irq)| irq))
            .collect();
        let mut conflicts = Vec::new();
        for (index, dev) in vm.virtio_devices.iter().enumerate() {
            let irq = dev.effective_irq(index);
            if !(GIC_SPI_BASE..=max_irq).contains(&irq) || !used.insert(irq) {
                conflicts.push((index, irq));
            }
        }
        // Do not steal a later device's line or alter physical routing.
        let free = (GIC_SPI_BASE..=max_irq).filter(|irq| !used.contains(irq));
        for ((index, old), irq) in conflicts.into_iter().zip(free) {
            let dev = &mut vm.virtio_devices[index];
            dev.irq = Some(irq);
            actions.push(format!(
                "Reassigned VM '{}' VirtIO '{}' IRQ {old} -> {irq}",
                vm.name, dev.name
            ));
        }
    }
}

fn bdf_candidates() -> impl Iterator<Item = u16> {
    // Prefer bus zero, devices 1..31, function zero.
    (1..32u16).map(|dev| dev << 3).chain(0..=u16::MAX)
}

fn fix_ivshmem_and_bdfs(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    let mut vm_bdfs: Vec<BTreeSet<u16>> = vec![BTreeSet::new(); cfg.vms.len()];
    let mut phys_bdfs: BTreeSet<u16> = BTreeSet::new();
    // First owners keep their addresses. Before fixing earlier rows reserve
    // PCI devices and doorbells that have not yet been visited.
    let mut reserved_phys: BTreeSet<_> = cfg
        .vms
        .iter()
        .flat_map(|vm| &vm.pci_devices)
        .filter_map(|pci| parse_bdf(&pci.bdf))
        .collect();

    for (vm_idx, vm) in cfg.vms.iter_mut().enumerate() {
        if vm.pci_devices.is_empty() {
            continue;
        }
        let mut reserved: BTreeSet<_> = vm
            .pci_devices
            .iter()
            .filter_map(|pci| parse_bdf(pci.vbdf.as_deref().unwrap_or(&pci.bdf)))
            .chain(
                cfg.ivshmem_channels
                    .iter()
                    .flat_map(|ch| &ch.peers)
                    .filter(|p| p.vm_name == vm.name)
                    .filter_map(|p| parse_bdf(&p.bdf)),
            )
            .collect();
        for pci in &mut vm.pci_devices {
            // 1. Ensure physical PCI BDF is valid and globally unique across all VMs.
            let phys_ok = parse_bdf(&pci.bdf).filter(|&b| phys_bdfs.insert(b));
            if phys_ok.is_none() {
                let old = pci.bdf.clone();
                let Some(new_phys) = bdf_candidates().find(|bdf| {
                    !reserved_phys.contains(bdf) && (pci.vbdf.is_some() || !reserved.contains(bdf))
                }) else {
                    // No free function. Leave the conflict visible to the caller.
                    continue;
                };
                reserved_phys.insert(new_phys);
                let new_str = format_bdf(new_phys);
                pci.bdf = new_str.clone();
                actions.push(format!(
                    "Reassigned colliding/invalid physical PCI BDF '{old}' -> '{new_str}' in VM '{}'",
                    vm.name
                ));
                if pci.vbdf.is_none() {
                    reserved.insert(new_phys);
                    vm_bdfs[vm_idx].insert(new_phys);
                    continue;
                }
            }

            // 2. Ensure virtual PCI BDF (vbdf or bdf) is valid and unique within this VM.
            let virt_str = pci.vbdf.as_deref().unwrap_or(&pci.bdf);
            match parse_bdf(virt_str) {
                Some(bdf) if vm_bdfs[vm_idx].insert(bdf) => {}
                _ => {
                    let Some(free) = bdf_candidates().find(|&bdf| reserved.insert(bdf)) else {
                        continue;
                    };
                    vm_bdfs[vm_idx].insert(free);
                    let new_bdf = format_bdf(free);
                    let old = virt_str.to_string();
                    pci.vbdf = Some(new_bdf.clone());
                    actions.push(format!(
                        "Reassigned colliding/invalid virtual PCI BDF '{old}' -> '{new_bdf}' in VM '{}'",
                        vm.name
                    ));
                }
            }
        }
    }

    let vm_indices: BTreeMap<_, _> = cfg
        .vms
        .iter()
        .enumerate()
        .map(|(i, vm)| (vm.name.as_str(), i))
        .collect();
    let mut reserved_channels = cfg
        .ivshmem_channels
        .iter()
        .map(|ch| ch.name.clone())
        .collect();
    let mut seen_channels = BTreeSet::<String>::new();
    let mut reassign = Vec::new();
    for (ch_idx, ch) in cfg.ivshmem_channels.iter_mut().enumerate() {
        if ch.name.trim().is_empty() || !seen_channels.insert(ch.name.clone()) {
            let new_name = reserve_name(&mut reserved_channels, format!("ivshmem-ch{ch_idx}"));
            let old = ch.name.clone();
            ch.name = new_name.clone();
            seen_channels.insert(new_name.clone());
            actions.push(format!(
                "Renamed duplicate/empty IVSHMEM channel '{old}' -> '{new_name}'"
            ));
        }

        // A missing or duplicate endpoint carries no authorization to map this
        // channel into another VM. Keep the remaining owners in their original order.
        let mut used_vms_in_channel = BTreeSet::<usize>::new();
        let mut fixed_peers = Vec::with_capacity(ch.peers.len());
        for peer in ch.peers.drain(..) {
            let orig_idx = vm_indices.get(peer.vm_name.as_str()).copied();
            let resolved_idx = match orig_idx {
                Some(i) if used_vms_in_channel.insert(i) => i,
                other => {
                    let reason = if other.is_some() {
                        "duplicate"
                    } else {
                        "unknown"
                    };
                    actions.push(format!(
                        "Removed {reason} IVSHMEM '{}' peer VM '{}'",
                        ch.name, peer.vm_name
                    ));
                    continue;
                }
            };

            if !parse_bdf(&peer.bdf).is_some_and(|bdf| {
                cfg.platform.ecam_contains_bdf(bdf) && vm_bdfs[resolved_idx].insert(bdf)
            }) {
                reassign.push((ch_idx, fixed_peers.len(), resolved_idx));
            }
            fixed_peers.push(peer);
        }
        ch.peers = fixed_peers;
    }

    // Keep reachable endpoints in place. An exhausted guest ECAM needs
    // manual intervention, not a BDF on an inaccessible bus.
    for (ch_idx, peer_idx, vm_idx) in reassign {
        if let Some(bdf) = bdf_candidates()
            .take_while(|&bdf| cfg.platform.ecam_contains_bdf(bdf))
            .find(|&bdf| vm_bdfs[vm_idx].insert(bdf))
        {
            let ch = &mut cfg.ivshmem_channels[ch_idx];
            let peer = &mut ch.peers[peer_idx];
            let new_bdf = format_bdf(bdf);
            actions.push(format!(
                "Reassigned IVSHMEM '{}' peer VM '{}' BDF '{}' -> '{new_bdf}'",
                ch.name, peer.vm_name, peer.bdf
            ));
            peer.bdf = new_bdf;
        }
    }
}

fn fix_acl_slice(acls: &mut [SysRegAcl], scope: &str, actions: &mut Vec<String>) {
    for acl in acls {
        if acl.reg_addr == 0 || (acl.reg_addr & !0x3) == 0 {
            let old = acl.reg_addr;
            acl.reg_addr = 0xFDD2_0000;
            actions.push(format!(
                "Set invalid reg_addr 0x{old:x} on ACL '{scope}:{}' -> 0x{:x}",
                acl.name, acl.reg_addr
            ));
        } else if acl.reg_addr & 0x3 != 0 {
            let aligned = acl.reg_addr & !0x3;
            actions.push(format!(
                "Aligned ACL '{scope}:{}' reg_addr 0x{:x} -> 0x{aligned:x}",
                acl.name, acl.reg_addr
            ));
            acl.reg_addr = aligned;
        }
        let overlap = acl.set_only_mask & acl.clear_only_mask;
        if overlap != 0 {
            acl.set_only_mask &= !overlap;
            actions.push(format!(
                "Cleared conflicting set/clear overlap bits 0x{overlap:x} on ACL '{scope}:{}'",
                acl.name
            ));
        }
        let required = acl.set_only_mask | acl.clear_only_mask;
        if (required & !acl.write_mask) != 0 {
            acl.write_mask |= required;
            actions.push(format!(
                "Expanded write_mask on ACL '{scope}:{}' -> 0x{:x}",
                acl.name, acl.write_mask
            ));
        }
    }
}

fn fix_sys_reg_acls(cfg: &mut HyperSystemConfig, actions: &mut Vec<String>) {
    fix_acl_slice(&mut cfg.default_sys_reg_acl, "default", actions);
    for vm in &mut cfg.vms {
        for dev in &mut vm.passthrough_devices {
            let scope = format!("{}:{}", vm.name, dev.name);
            fix_acl_slice(&mut dev.sys_reg_acls, &scope, actions);
        }
    }
}
