// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::schema::{
    parse_bdf, Diagnostic, GicVersion, HyperSystemConfig, IvshmemChannelConfig, MemoryRegion,
    Severity, SysRegAcl, ValidationReport, VirtioDeviceConfig, GIC_MAX_INTID, GIC_PPI_BASE,
    GIC_SPI_BASE, PAGE_SIZE_4K, STAGE2_ADDRESS_LIMIT,
};

#[derive(Clone, Copy)]
enum SpanRef {
    Hypervisor(u32),
    VmRam(u32, u32),
    VmMmio(u32, u32, u32),
    VmVirtio(u32, u32),
    VmFixed(u32, &'static str),
    Ivshmem(u32),
}

impl SpanRef {
    #[cold]
    fn owner_label(self, cfg: &HyperSystemConfig) -> String {
        match self {
            Self::Hypervisor(idx) => {
                format!(
                    "hypervisor:{}",
                    cfg.hypervisor_reserved_ram[idx as usize].name
                )
            }
            Self::VmRam(vm_idx, mem_idx) => {
                let vm = &cfg.vms[vm_idx as usize];
                format!("vm:{}:{}", vm.name, vm.memory[mem_idx as usize].name)
            }
            Self::VmMmio(vm_idx, dev_idx, _) => {
                let vm = &cfg.vms[vm_idx as usize];
                format!(
                    "vm:{}:{}",
                    vm.name, vm.passthrough_devices[dev_idx as usize].name
                )
            }
            Self::VmVirtio(vm_idx, dev_idx) => {
                let vm = &cfg.vms[vm_idx as usize];
                format!(
                    "vm:{}:virtio:{}",
                    vm.name, vm.virtio_devices[dev_idx as usize].name
                )
            }
            Self::VmFixed(vm_idx, name) => format!("vm:{}:{name}", cfg.vms[vm_idx as usize].name),
            Self::Ivshmem(ch_idx) => {
                format!("ivshmem:{}", cfg.ivshmem_channels[ch_idx as usize].name)
            }
        }
    }

    #[cold]
    fn ipa_label(self, cfg: &HyperSystemConfig) -> String {
        match self {
            Self::VmRam(vm_idx, mem_idx) => {
                format!(
                    "ram:{}",
                    cfg.vms[vm_idx as usize].memory[mem_idx as usize].name
                )
            }
            Self::VmMmio(vm_idx, dev_idx, mmio_idx) => {
                let dev = &cfg.vms[vm_idx as usize].passthrough_devices[dev_idx as usize];
                format!(
                    "mmio:{}:{}",
                    dev.name, dev.mmio_regions[mmio_idx as usize].name
                )
            }
            _ => self.owner_label(cfg),
        }
    }

    #[cold]
    fn path(self) -> String {
        match self {
            Self::Hypervisor(idx) => format!("hypervisor_reserved_ram[{idx}]"),
            Self::VmRam(vm_idx, mem_idx) => format!("vms[{vm_idx}].memory[{mem_idx}]"),
            Self::VmMmio(vm_idx, dev_idx, mmio_idx) => {
                format!("vms[{vm_idx}].passthrough_devices[{dev_idx}].mmio_regions[{mmio_idx}]")
            }
            Self::VmVirtio(vm_idx, dev_idx) => {
                format!("vms[{vm_idx}].virtio_devices[{dev_idx}].mmio_base")
            }
            Self::VmFixed(vm_idx, _) => format!("vms[{vm_idx}]"),
            Self::Ivshmem(ch_idx) => format!("ivshmem_channels[{ch_idx}].phys_addr"),
        }
    }
}

#[derive(Clone, Copy)]
struct CompactSpan {
    start: u64,
    end: u64,
    owner: SpanRef,
}

const EMPTY_SPAN: CompactSpan = CompactSpan {
    start: 0,
    end: 0,
    owner: SpanRef::Hypervisor(0),
};

/// Stack-backed buffer avoiding heap allocation for up to `N` elements.
struct StackVec<T: Copy, const N: usize> {
    inline: [T; N],
    len: usize,
    heap: Vec<T>,
}

impl<T: Copy, const N: usize> StackVec<T, N> {
    #[inline]
    fn new(fill: T) -> Self {
        Self {
            inline: [fill; N],
            len: 0,
            heap: Vec::new(),
        }
    }

    #[inline]
    fn push(&mut self, item: T) {
        if self.heap.is_empty() {
            if self.len < N {
                self.inline[self.len] = item;
                self.len += 1;
                return;
            }
            self.heap.reserve(N * 2);
            self.heap.extend_from_slice(&self.inline);
        }
        self.heap.push(item);
    }

    #[inline]
    fn as_slice(&self) -> &[T] {
        if self.heap.is_empty() {
            &self.inline[..self.len]
        } else {
            self.heap.as_slice()
        }
    }

    #[inline]
    fn as_mut_slice(&mut self) -> &mut [T] {
        if self.heap.is_empty() {
            &mut self.inline[..self.len]
        } else {
            self.heap.as_mut_slice()
        }
    }
}

/// Sorted VM name lookup index; stack-allocated for up to 32 VMs.
struct VmNameIndex<'a>(StackVec<(&'a str, usize), 32>);

impl<'a> VmNameIndex<'a> {
    fn build(cfg: &'a HyperSystemConfig, diags: &mut Vec<Diagnostic>) -> Self {
        let mut idx = StackVec::new(("", 0));
        if cfg.vms.len() > 32 {
            idx.heap.reserve(cfg.vms.len());
        }

        for (vm_idx, vm) in cfg.vms.iter().enumerate() {
            if vm.name.trim().is_empty() {
                push_err(
                    diags,
                    "VM_EMPTY_NAME",
                    format!("vms[{vm_idx}].name"),
                    "VM name must not be empty",
                    "Assign a unique non-empty VM name.",
                );
            } else {
                idx.push((vm.name.as_str(), vm_idx));
            }
        }

        let slice = idx.as_mut_slice();
        if slice.len() > 1 {
            if slice.windows(2).any(|w| w[0].0 > w[1].0) {
                slice.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(&b.1)));
            }
            for pair in slice.windows(2) {
                if pair[0].0 == pair[1].0 {
                    let (name, prev_idx) = pair[0];
                    let dup_idx = pair[1].1;
                    push_err(
                        diags,
                        "VM_DUPLICATE_NAME",
                        format!("vms[{dup_idx}].name"),
                        format!("Duplicate VM name '{name}' (already used at vms[{prev_idx}])"),
                        "Give every VM a unique name.",
                    );
                }
            }
        }
        Self(idx)
    }

    #[inline]
    fn get(&self, name: &str) -> Option<usize> {
        let slice = self.0.as_slice();
        let pos = slice.binary_search_by_key(&name, |&(n, _)| n).ok()?;
        let mut first = pos;
        while first > 0 && slice[first - 1].0 == name {
            first -= 1;
        }
        Some(slice[first].1)
    }
}

/// Validates a [`HyperSystemConfig`] for physical isolation, resource exclusivity,
/// alignment, GIC IRQ bounds, PCI/IVSHMEM BDF collisions, and CRU/PMUCRU register ACL safety.
pub fn validate_config(cfg: &HyperSystemConfig) -> ValidationReport {
    let mut diags = Vec::new();

    validate_platform(cfg, &mut diags);
    validate_default_sys_reg_acls(cfg, &mut diags);
    let vm_names = validate_vm_identities_and_cpus(cfg, &mut diags);
    validate_physical_and_guest_memory(cfg, &mut diags);
    validate_irqs(cfg, &mut diags);
    validate_virtual_irqs(cfg, &mut diags);
    validate_ivshmem_and_bdfs(cfg, &vm_names, &mut diags);
    // The host launcher opens each block image for writing. EL2 itself does
    // not interpret host paths and has no filesystem.
    #[cfg(feature = "std")]
    if cfg.board_name == "qemu-virt" {
        validate_qemu_disks(cfg, &mut diags);
    }

    let valid = !diags.iter().any(|d| d.severity == Severity::Error);
    ValidationReport {
        valid,
        diagnostics: diags,
    }
}

#[cfg(feature = "std")]
fn validate_qemu_disks(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>) {
    use alloc::collections::btree_map::Entry;

    let mut disks = BTreeMap::new();
    for (vm_index, vm) in cfg.vms.iter().enumerate() {
        for (index, dev) in vm.virtio_devices.iter().enumerate() {
            if dev.kind != crate::VirtioDeviceKind::Blk {
                continue;
            }
            let field = || format!("vms[{vm_index}].virtio_devices[{index}].backend_path");
            // Resolve only lexical aliases. The bundle can run on another host.
            let Some(key) = crate::export_qemu::disk_key(&dev.backend_path) else {
                push_err(
                    diags,
                    "QEMU_DISK_PATH_INVALID",
                    field(),
                    "Missing or invalid QEMU block image path",
                    "Specify a raw disk image path.",
                );
                continue;
            };
            match disks.entry(key) {
                Entry::Vacant(slot) => {
                    slot.insert((vm_index, index));
                }
                Entry::Occupied(slot) => {
                    let (owner, disk) = slot.get();
                    push_err(
                        diags,
                        "QEMU_DISK_CONFLICT",
                        field(),
                        format!(
                            "Writable disk already used by vms[{owner}].virtio_devices[{disk}]"
                        ),
                        "Use a separate raw disk image for each QEMU block device.",
                    );
                }
            }
        }
    }
}

#[cold]
#[inline(never)]
fn push_err(
    diags: &mut Vec<Diagnostic>,
    code: &str,
    path: impl Into<String>,
    message: impl Into<String>,
    suggestion: impl Into<String>,
) {
    diags.push(Diagnostic {
        code: code.to_string(),
        severity: Severity::Error,
        path: path.into(),
        message: message.into(),
        suggestion: suggestion.into(),
    });
}

#[cold]
#[inline(never)]
fn push_warn(
    diags: &mut Vec<Diagnostic>,
    code: &str,
    path: impl Into<String>,
    message: impl Into<String>,
    suggestion: impl Into<String>,
) {
    diags.push(Diagnostic {
        code: code.to_string(),
        severity: Severity::Warning,
        path: path.into(),
        message: message.into(),
        suggestion: suggestion.into(),
    });
}

#[inline]
fn check_stage2_pa(diags: &mut Vec<Diagnostic>, owner: SpanRef, start: u64, end: u64) {
    if end <= STAGE2_ADDRESS_LIMIT {
        return;
    }
    let path = match owner {
        SpanRef::Ivshmem(_) => owner.path(),
        _ => format!("{}.host_pa", owner.path()),
    };
    push_err(
        diags,
        "PA_OUT_OF_RANGE",
        path,
        format!("Physical range [0x{start:x}, 0x{end:x}) exceeds the 48-bit Stage-2 output address limit"),
        "Check the board memory map. The entire mapped physical range must fit below 2^48.",
    );
}

#[inline(always)]
fn check_region_alignment(
    diags: &mut Vec<Diagnostic>,
    region: &MemoryRegion,
    owner: SpanRef,
    code_prefix: &str,
) -> Option<(u64, u64)> {
    if region.size == 0 {
        push_err(
            diags,
            &format!("{code_prefix}_ZERO_SIZE"),
            owner.path(),
            format!("Region '{}' has zero size", region.name),
            "Specify a non-zero 4 KiB-aligned size (>= 0x1000).",
        );
        return None;
    }
    if (region.host_pa | region.guest_ipa | region.size) & (PAGE_SIZE_4K - 1) != 0 {
        push_err(
            diags,
            &format!("{code_prefix}_UNALIGNED_4K"),
            owner.path(),
            format!(
                "Region '{}' (PA=0x{:x}, IPA=0x{:x}, size=0x{:x}) is not 4 KiB aligned",
                region.name, region.host_pa, region.guest_ipa, region.size
            ),
            "Align host_pa, guest_ipa, and size to 4096-byte (0x1000) Stage-2 page boundaries.",
        );
    }
    let pa_end = match region.host_end() {
        Some(end) => end,
        None => {
            push_err(
                diags,
                &format!("{code_prefix}_PA_OVERFLOW"),
                owner.path(),
                format!("Region '{}' host physical range overflows u64", region.name),
                "Reduce host_pa or size so host_pa + size fits in 64 bits.",
            );
            return None;
        }
    };
    if matches!(owner, SpanRef::VmRam(..) | SpanRef::VmMmio(..)) {
        check_stage2_pa(diags, owner, region.host_pa, pa_end);
    }
    if region.guest_end().is_none() {
        push_err(
            diags,
            &format!("{code_prefix}_IPA_OVERFLOW"),
            owner.path(),
            format!("Region '{}' guest IPA range overflows u64", region.name),
            "Reduce guest_ipa or size so guest_ipa + size fits in 64 bits.",
        );
        return None;
    }
    Some((region.host_pa, pa_end))
}

/// O(N log N) sort-and-sweep interval overlap detector with O(N) already-sorted fast path.
fn check_span_overlaps(
    cfg: &HyperSystemConfig,
    diags: &mut Vec<Diagnostic>,
    spans: &mut [CompactSpan],
    ipa_mode: bool,
) {
    if spans.len() < 2 {
        return;
    }
    // Fast linear check: if already sorted and strictly disjoint, skip sort + sweep.
    let mut sorted_disjoint = true;
    for pair in spans.windows(2) {
        if pair[1].start < pair[0].end {
            sorted_disjoint = false;
            break;
        }
    }
    if sorted_disjoint {
        return;
    }

    spans.sort_unstable_by_key(|s| (s.start, s.end));
    for i in 0..spans.len() {
        let a = spans[i];
        for &b in &spans[(i + 1)..] {
            if b.start >= a.end {
                break;
            }
            let (a_lbl, b_lbl) = if ipa_mode {
                (a.owner.ipa_label(cfg), b.owner.ipa_label(cfg))
            } else {
                (a.owner.owner_label(cfg), b.owner.owner_label(cfg))
            };
            let (code, kind, suggestion, path) = match (ipa_mode, a.owner, b.owner) {
                (true, _, _) => (
                    "IPA_OVERLAP",
                    "Guest IPA",
                    "Keep guest RAM, passthrough MMIO, shared memory and virtual device windows disjoint.",
                    if matches!(b.owner, SpanRef::VmFixed(..)) { a.owner.path() } else { b.owner.path() },
                ),
                (false, SpanRef::VmMmio(..), SpanRef::VmMmio(..)) => (
                    "MMIO_OVERLAP",
                    "Passthrough MMIO",
                    "Ensure each hardware MMIO range is assigned exclusively to at most one VM.",
                    b.owner.path(),
                ),
                (false, mmio @ SpanRef::VmMmio(..), _) | (false, _, mmio @ SpanRef::VmMmio(..)) => (
                    "MMIO_RAM_OVERLAP",
                    "Passthrough MMIO and physical memory",
                    "Check the device address against the board memory map and keep its MMIO separate from RAM.",
                    format!("{}.host_pa", mmio.path()),
                ),
                _ => (
                    "PA_OVERLAP",
                    "Physical memory",
                    "Partition host_pa ranges disjointly across hypervisor reserved RAM, VMs, and IVSHMEM.",
                    b.owner.path(),
                ),
            };
            push_err(
                diags,
                code,
                path,
                format!(
                    "{kind} overlap between {a_lbl} [0x{:x}..0x{:x}) and {b_lbl} [0x{:x}..0x{:x})",
                    a.start, a.end, b.start, b.end
                ),
                suggestion,
            );
        }
    }
}

#[inline]
fn is_valid_ppi(irq: u32) -> bool {
    (GIC_PPI_BASE..GIC_SPI_BASE).contains(&irq)
}

fn validate_platform(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>) {
    let p = &cfg.platform;
    if p.cpu_count == 0 {
        push_err(
            diags,
            "PLAT_NO_CPUS",
            "platform.cpu_count",
            "Platform must declare at least 1 physical CPU core",
            "Set platform.cpu_count >= 1 and populate cpu_mpidrs.",
        );
    }
    if p.cpu_mpidrs.len() != p.cpu_count as usize {
        push_warn(
            diags,
            "PLAT_MPIDR_LEN_MISMATCH",
            "platform.cpu_mpidrs",
            format!(
                "cpu_mpidrs length ({}) does not match cpu_count ({})",
                p.cpu_mpidrs.len(),
                p.cpu_count
            ),
            "Ensure cpu_mpidrs contains one hardware MPIDR per physical CPU core.",
        );
    }

    for (idx, ram) in p.ram_regions.iter().enumerate() {
        if ram.size == 0 {
            push_err(
                diags,
                "PLAT_RAM_ZERO_SIZE",
                format!("platform.ram_regions[{idx}].size"),
                format!("Platform RAM region '{}' has zero size", ram.name),
                "Specify a non-zero size for each platform RAM region.",
            );
        } else if ram.host_end().is_none() {
            push_err(
                diags,
                "PLAT_RAM_PA_OVERFLOW",
                format!("platform.ram_regions[{idx}]"),
                format!(
                    "Platform RAM region '{}' host_pa + size overflows u64",
                    ram.name
                ),
                "Reduce host_pa or size so the physical RAM range fits in 64 bits.",
            );
        }
    }

    let gic = &p.gic;
    if gic.gicd_base == 0 || gic.gicd_size == 0 {
        push_err(
            diags,
            "GIC_MISSING_GICD",
            "platform.gic.gicd_base",
            "GIC Distributor (GICD) base address or size is zero",
            "Configure valid GICD physical base and size for the target SoC.",
        );
    }
    if matches!(gic.version, GicVersion::V3 | GicVersion::V4)
        && (gic.gicr_base == 0 || gic.gicr_size == 0)
    {
        push_err(
            diags,
            "GICV3_MISSING_GICR",
            "platform.gic.gicr_base",
            "GICv3/v4 platform requires non-zero GICR base and size",
            "Set platform.gic.gicr_base and gicr_size.",
        );
    }
    for (field, base, size) in [
        ("gicd", gic.gicd_base, gic.gicd_size),
        ("gicr", gic.gicr_base, gic.gicr_size),
        ("gits", gic.gits_base, gic.gits_size),
        ("gicc", gic.gicc_base, gic.gicc_size),
        ("gich", gic.gich_base, gic.gich_size),
        ("gicv", gic.gicv_base, gic.gicv_size),
    ] {
        if size > 0 && base.checked_add(size).is_none() {
            push_err(
                diags,
                "GIC_RANGE_OVERFLOW",
                format!("platform.gic.{field}_base"),
                format!("GIC {field} range (base=0x{base:x}, size=0x{size:x}) overflows u64"),
                "Ensure GIC base + size fits within 64-bit physical address space.",
            );
        }
    }
    if gic.max_spi_irq > GIC_MAX_INTID {
        push_err(
            diags,
            "GIC_MAX_IRQ_OUT_OF_RANGE",
            "platform.gic.max_spi_irq",
            format!(
                "GIC max_spi_irq ({}) exceeds architectural limit ({GIC_MAX_INTID})",
                gic.max_spi_irq
            ),
            "Set max_spi_irq <= 1019.",
        );
    }
    if !is_valid_ppi(gic.maintenance_irq) {
        push_err(
            diags,
            "GIC_INVALID_PPI_IRQ",
            "platform.gic.maintenance_irq",
            format!(
                "GIC maintenance IRQ {} is outside valid PPI range [{GIC_PPI_BASE}..={}]",
                gic.maintenance_irq,
                GIC_SPI_BASE - 1
            ),
            "Set platform.gic.maintenance_irq to a valid GIC PPI (typically 25).",
        );
    }

    for (field, irq) in [
        ("phys_secure", p.timer.phys_secure),
        ("phys_nonsecure", p.timer.phys_nonsecure),
        ("virt", p.timer.virt),
        ("hyp", p.timer.hyp),
    ] {
        if !is_valid_ppi(irq) {
            push_err(
                diags,
                "TIMER_INVALID_PPI_IRQ",
                format!("platform.timer.{field}"),
                format!(
                    "ARM Generic Timer '{field}' IRQ {irq} is outside valid PPI range [{GIC_PPI_BASE}..={}]",
                    GIC_SPI_BASE - 1
                ),
                "Assign ARM Generic Timer interrupts in the GIC PPI range 16..=31.",
            );
        }
    }

    if p.uart.base_addr == 0 {
        push_warn(
            diags,
            "UART_ZERO_BASE",
            "platform.uart.base_addr",
            "Platform UART base address is 0x0",
            "Set platform.uart.base_addr to the physical UART MMIO base.",
        );
    }
    if p.uart.size > 0 && p.uart.base_addr.checked_add(p.uart.size).is_none() {
        push_err(
            diags,
            "UART_RANGE_OVERFLOW",
            "platform.uart",
            format!(
                "Platform UART range (base=0x{:x}, size=0x{:x}) overflows u64",
                p.uart.base_addr, p.uart.size
            ),
            "Ensure platform.uart.base_addr + size fits within 64 bits.",
        );
    }

    if let Some(smmu) = &p.smmu {
        if smmu.size == 0 {
            push_err(
                diags,
                "SMMU_ZERO_SIZE",
                "platform.smmu.size",
                "Platform SMMU region has zero size",
                "Specify a non-zero MMIO size for platform.smmu.",
            );
        } else if smmu.base_addr.checked_add(smmu.size).is_none() {
            push_err(
                diags,
                "SMMU_RANGE_OVERFLOW",
                "platform.smmu",
                format!(
                    "Platform SMMU range (base=0x{:x}, size=0x{:x}) overflows u64",
                    smmu.base_addr, smmu.size
                ),
                "Ensure platform.smmu.base_addr + size fits within 64 bits.",
            );
        }
    }

    for (idx, pr) in p.pci_ranges.iter().enumerate() {
        if pr.bus_start > pr.bus_end {
            push_err(
                diags,
                "PCI_INVALID_BUS_RANGE",
                format!("platform.pci_ranges[{idx}]"),
                format!(
                    "PCI host range bus_start ({}) > bus_end ({})",
                    pr.bus_start, pr.bus_end
                ),
                "Ensure bus_start <= bus_end.",
            );
        }
        if (pr.cfg_size > 0 && pr.cfg_base.checked_add(pr.cfg_size).is_none())
            || (pr.apb_size > 0 && pr.apb_base.checked_add(pr.apb_size).is_none())
        {
            push_err(
                diags,
                "PCI_RANGE_OVERFLOW",
                format!("platform.pci_ranges[{idx}]"),
                "PCI host bridge cfg/apb range overflows u64",
                "Ensure PCI cfg_base + cfg_size and apb_base + apb_size fit in 64 bits.",
            );
        }
        for (bar_idx, bar) in pr.bar_spaces.iter().enumerate() {
            if bar.size == 0 || bar.host_end().is_none() {
                push_err(
                    diags,
                    "PCI_BAR_INVALID",
                    format!("platform.pci_ranges[{idx}].bar_spaces[{bar_idx}]"),
                    format!(
                        "PCI BAR space '{}' has zero size or overflowing range",
                        bar.name
                    ),
                    "Specify a valid non-zero, non-overflowing PCI BAR space.",
                );
            }
        }
    }

    if p.vdev_bus_size > 0 && p.vdev_bus_base.checked_add(p.vdev_bus_size).is_none() {
        push_err(
            diags,
            "VDEV_BUS_OVERFLOW",
            "platform.vdev_bus_base",
            format!(
                "Platform vdev_bus range (base=0x{:x}, size=0x{:x}) overflows u64",
                p.vdev_bus_base, p.vdev_bus_size
            ),
            "Ensure platform.vdev_bus_base + vdev_bus_size fits within 64 bits.",
        );
    }
}

fn validate_sys_reg_acl_list(
    acls: &[SysRegAcl],
    vm_and_dev: Option<(usize, usize)>,
    diags: &mut Vec<Diagnostic>,
) {
    let make_path = |idx: usize| match vm_and_dev {
        Some((vm_idx, dev_idx)) => {
            format!("vms[{vm_idx}].passthrough_devices[{dev_idx}].sys_reg_acls[{idx}]")
        }
        None => format!("default_sys_reg_acl[{idx}]"),
    };

    for (idx, acl) in acls.iter().enumerate() {
        if acl.reg_addr == 0 {
            push_err(
                diags,
                "ACL_ZERO_REG_ADDR",
                make_path(idx),
                format!("SysRegAcl '{}' has reg_addr = 0x0", acl.name),
                "Specify a valid 32-bit aligned MMIO register physical address.",
            );
        } else if acl.reg_addr & 0x3 != 0 {
            push_err(
                diags,
                "ACL_UNALIGNED_REG_ADDR",
                make_path(idx),
                format!(
                    "SysRegAcl '{}' reg_addr 0x{:x} is not 4-byte aligned",
                    acl.name, acl.reg_addr
                ),
                "Align CRU/PMUCRU register addresses to 4-byte boundaries.",
            );
        } else if SysRegAcl::page_end(acl.reg_addr).is_none() {
            push_err(
                diags,
                "VDEV_MMIO_OVERFLOW",
                make_path(idx),
                format!(
                    "SysRegAcl '{}' requires a Vsyscfg window beyond u64",
                    acl.name
                ),
                "Leave room for the 8-byte access and its last complete MMIO page.",
            );
        }
        if (acl.set_only_mask & acl.clear_only_mask) != 0 {
            push_err(
                diags,
                "ACL_CONFLICTING_HL_MASKS",
                make_path(idx),
                format!(
                    "SysRegAcl '{}' has overlapping set_only_mask (0x{:x}) and clear_only_mask (0x{:x})",
                    acl.name, acl.set_only_mask, acl.clear_only_mask
                ),
                "Ensure set_only_mask (h_mask) and clear_only_mask (l_mask) are disjoint bitmasks.",
            );
        }
        let restricted_bits = acl.set_only_mask | acl.clear_only_mask;
        if (restricted_bits & !acl.write_mask) != 0 {
            push_err(
                diags,
                "ACL_MASK_OUTSIDE_WRITE_MASK",
                make_path(idx),
                format!(
                    "SysRegAcl '{}' has set/clear bits (0x{:x}) outside write_mask (0x{:x})",
                    acl.name, restricted_bits, acl.write_mask
                ),
                "Every bit in set_only_mask/clear_only_mask must also be permitted in write_mask.",
            );
        }
        if acl.write_mask == 0
            && acl.set_only_mask == 0
            && acl.clear_only_mask == 0
            && acl.cache_value == 0
        {
            push_warn(
                diags,
                "ACL_NOOP_ENTRY",
                make_path(idx),
                format!(
                    "SysRegAcl '{}' has all-zero masks and cache_value",
                    acl.name
                ),
                "Remove unused ACL entry or set write_mask/cache_value.",
            );
        }
    }
}

fn validate_default_sys_reg_acls(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>) {
    if !cfg.default_sys_reg_acl.is_empty() {
        validate_sys_reg_acl_list(&cfg.default_sys_reg_acl, None, diags);
    }
    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        for (dev_idx, dev) in vm.passthrough_devices.iter().enumerate() {
            if !dev.sys_reg_acls.is_empty() {
                validate_sys_reg_acl_list(&dev.sys_reg_acls, Some((vm_idx, dev_idx)), diags);
            }
        }
    }
}

fn validate_vm_identities_and_cpus<'a>(
    cfg: &'a HyperSystemConfig,
    diags: &mut Vec<Diagnostic>,
) -> VmNameIndex<'a> {
    let vm_names = VmNameIndex::build(cfg, diags);

    let mut low_id_mask: u128 = 0;
    let mut high_ids: Vec<(u16, usize)> = Vec::new();
    // Stack-backed core ownership table for physical cores 0..64:
    // 0 = unowned, non-zero = ((vm_idx + 1) << 1) | u64::from(exclusive).
    let mut low_cores = [0u64; 64];
    let mut high_cores: BTreeMap<u32, (usize, bool)> = BTreeMap::new();

    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        if vm.id == u16::MAX {
            push_err(
                diags,
                "VM_ID_OUT_OF_RANGE",
                format!("vms[{vm_idx}].id"),
                "VM ID 65535 cannot be converted to a one-based runtime VMID",
                "Choose a unique VM ID in 0..=65534.",
            );
        }
        if vm.id < 128 {
            let bit = 1u128 << vm.id;
            if (low_id_mask & bit) != 0 {
                let prev_name = cfg.vms[..vm_idx]
                    .iter()
                    .find(|prev| prev.id == vm.id)
                    .map(|prev| prev.name.as_str())
                    .unwrap_or("");
                push_err(
                    diags,
                    "VM_DUPLICATE_ID",
                    format!("vms[{vm_idx}].id"),
                    format!(
                        "Duplicate VM id {} shared by '{}' and '{}'",
                        vm.id, prev_name, vm.name
                    ),
                    "Assign a unique numeric VM ID to each VM.",
                );
            } else {
                low_id_mask |= bit;
            }
        } else if let Some(&(_, prev_idx)) = high_ids.iter().find(|&&(id, _)| id == vm.id) {
            push_err(
                diags,
                "VM_DUPLICATE_ID",
                format!("vms[{vm_idx}].id"),
                format!(
                    "Duplicate VM id {} shared by '{}' and '{}'",
                    vm.id, cfg.vms[prev_idx].name, vm.name
                ),
                "Assign a unique numeric VM ID to each VM.",
            );
        } else {
            high_ids.push((vm.id, vm_idx));
        }

        if vm.priority >= 255 {
            push_warn(
                diags,
                "VM_IDLE_PRIORITY",
                format!("vms[{vm_idx}].priority"),
                format!(
                    "VM '{}' priority {} collides with idle priority 255",
                    vm.name, vm.priority
                ),
                "Set VM priority to 0..=254.",
            );
        }

        if vm.vcpu_count == 0 {
            push_err(
                diags,
                "VM_ZERO_VCPUS",
                format!("vms[{vm_idx}].vcpu_count"),
                format!("VM '{}' has vcpu_count = 0", vm.name),
                "Configure at least 1 vCPU for each VM.",
            );
        }

        if vm.vcpu_affinity.len() != vm.vcpu_count as usize {
            push_err(
                diags,
                "CPU_AFFINITY_COUNT_MISMATCH",
                format!("vms[{vm_idx}].vcpu_affinity"),
                format!(
                    "VM '{}' vcpu_count ({}) does not match vcpu_affinity.len() ({})",
                    vm.name,
                    vm.vcpu_count,
                    vm.vcpu_affinity.len()
                ),
                "Provide exactly one physical CPU core ID per vCPU in vcpu_affinity.",
            );
        }

        let mut local_mask_low: u128 = 0;
        let mut local_high_cores: Vec<u32> = Vec::new();

        for (vcpu_idx, &pcpu) in vm.vcpu_affinity.iter().enumerate() {
            if pcpu >= cfg.platform.cpu_count {
                push_err(
                    diags,
                    "CPU_CORE_OUT_OF_RANGE",
                    format!("vms[{vm_idx}].vcpu_affinity[{vcpu_idx}]"),
                    format!(
                        "VM '{}' vCPU {vcpu_idx} pinned to core {pcpu}, but platform only has {} cores (0..{})",
                        vm.name,
                        cfg.platform.cpu_count,
                        cfg.platform.cpu_count.saturating_sub(1)
                    ),
                    "Pin vCPU to a valid physical core index < platform.cpu_count.",
                );
                continue;
            }

            let dup_in_vm = if pcpu < 128 {
                let bit = 1u128 << pcpu;
                let was_set = (local_mask_low & bit) != 0;
                local_mask_low |= bit;
                was_set
            } else if local_high_cores.contains(&pcpu) {
                true
            } else {
                local_high_cores.push(pcpu);
                false
            };

            if dup_in_vm {
                push_err(
                    diags,
                    "CPU_DUPLICATE_IN_VM",
                    format!("vms[{vm_idx}].vcpu_affinity[{vcpu_idx}]"),
                    format!(
                        "VM '{}' assigns multiple vCPUs to the same physical core {pcpu}",
                        vm.name
                    ),
                    "Assign distinct physical cores to each vCPU of the same VM.",
                );
                continue;
            }

            if (pcpu as usize) < low_cores.len() {
                let slot = &mut low_cores[pcpu as usize];
                if *slot != 0 {
                    let prev_vm_idx = ((*slot >> 1) - 1) as usize;
                    let prev_excl = (*slot & 1) != 0;
                    if prev_excl || vm.exclusive_cpus {
                        push_err(
                            diags,
                            "CPU_CORE_CONFLICT",
                            format!("vms[{vm_idx}].vcpu_affinity[{vcpu_idx}]"),
                            format!(
                                "Physical core {pcpu} conflict between VM '{}' and VM '{}'",
                                cfg.vms[prev_vm_idx].name, vm.name
                            ),
                            "Partition physical CPU cores exclusively across VMs or disable exclusive_cpus.",
                        );
                        // Upgrade stored ownership to exclusive so any later shared VM is also caught.
                        if !prev_excl && vm.exclusive_cpus {
                            *slot = (((vm_idx as u64) + 1) << 1) | 1;
                        }
                    }
                } else {
                    *slot = (((vm_idx as u64) + 1) << 1) | u64::from(vm.exclusive_cpus);
                }
            } else if let Some((prev_vm_idx, prev_excl)) = high_cores.get_mut(&pcpu) {
                if *prev_excl || vm.exclusive_cpus {
                    let prev_name = cfg.vms[*prev_vm_idx].name.as_str();
                    push_err(
                        diags,
                        "CPU_CORE_CONFLICT",
                        format!("vms[{vm_idx}].vcpu_affinity[{vcpu_idx}]"),
                        format!(
                            "Physical core {pcpu} conflict between VM '{prev_name}' and VM '{}'",
                            vm.name
                        ),
                        "Partition physical CPU cores exclusively across VMs or disable exclusive_cpus.",
                    );
                    if !*prev_excl && vm.exclusive_cpus {
                        *prev_vm_idx = vm_idx;
                        *prev_excl = true;
                    }
                }
            } else {
                high_cores.insert(pcpu, (vm_idx, vm.exclusive_cpus));
            }
        }
    }

    vm_names
}

fn validate_physical_and_guest_memory(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>) {
    let mut pa_prev_end = 0u64;
    let mut pa_needs_full = false;

    for (idx, reg) in cfg.hypervisor_reserved_ram.iter().enumerate() {
        let owner = SpanRef::Hypervisor(idx as u32);
        if let Some((start, end)) = check_region_alignment(diags, reg, owner, "MEM") {
            if start < pa_prev_end {
                pa_needs_full = true;
            }
            pa_prev_end = end;
        }
    }

    let has_platform_ram = !cfg.platform.ram_regions.is_empty();

    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        if vm.memory.is_empty() {
            push_warn(
                diags,
                "VM_NO_MEMORY",
                format!("vms[{vm_idx}].memory"),
                format!("VM '{}' has no RAM regions configured", vm.name),
                "Add at least one RAM region for the VM.",
            );
        }

        for (mem_idx, reg) in vm.memory.iter().enumerate() {
            let owner = SpanRef::VmRam(vm_idx as u32, mem_idx as u32);
            if let Some((pa_start, pa_end)) = check_region_alignment(diags, reg, owner, "MEM") {
                if pa_start < pa_prev_end {
                    pa_needs_full = true;
                }
                pa_prev_end = pa_end;

                if has_platform_ram {
                    let contained = cfg.platform.ram_regions.iter().any(|ram| {
                        ram.host_end()
                            .is_some_and(|ram_end| pa_start >= ram.host_pa && pa_end <= ram_end)
                    });
                    if !contained {
                        push_warn(
                            diags,
                            "MEM_OUTSIDE_PLATFORM_RAM",
                            owner.path(),
                            format!(
                                "VM '{}' region '{}' [0x{:x}..0x{:x}) lies outside declared platform RAM",
                                vm.name, reg.name, pa_start, pa_end
                            ),
                            "Verify host_pa and size fall inside platform.ram_regions.",
                        );
                    }
                }
            }
        }

        check_vm_ipa_overlaps(cfg, vm_idx, diags);
    }

    for (ch_idx, ch) in cfg.ivshmem_channels.iter().enumerate() {
        if ch.phys_addr != 0 && ch.size > 0 {
            if let Some(end) = ch.phys_addr.checked_add(ch.size) {
                if !ch.peers.is_empty() {
                    check_stage2_pa(diags, SpanRef::Ivshmem(ch_idx as u32), ch.phys_addr, end);
                }
                if ch.phys_addr < pa_prev_end {
                    pa_needs_full = true;
                }
                pa_prev_end = end;
            }
        }
    }

    // Stage-2 maps passthrough MMIO into the same physical address space as
    // private RAM, reserved memory and explicit IVSHMEM backing.
    let mut mmio_count = 0;
    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        for (dev_idx, dev) in vm.passthrough_devices.iter().enumerate() {
            for (mmio_idx, reg) in dev.mmio_regions.iter().enumerate() {
                let owner = SpanRef::VmMmio(vm_idx as u32, dev_idx as u32, mmio_idx as u32);
                if let Some((start, end)) = check_region_alignment(diags, reg, owner, "MMIO") {
                    pa_needs_full |= start < pa_prev_end;
                    pa_prev_end = end;
                    mmio_count += 1;
                }
            }
        }
    }
    if pa_needs_full {
        check_pa_overlaps_slow(cfg, diags, mmio_count);
    }
}

/// Adjacent device windows can be checked as one continuous run in either
/// direction. Only use this pairwise check for small sets. A possible clash
/// still goes through the full sweep so it reports both original owners.
#[inline]
fn disjoint_runs(mut spans: &[CompactSpan]) -> bool {
    while let Some((first, rest)) = spans.split_first() {
        spans = rest;
        let (mut start, mut end) = (first.start, first.end);
        while let Some((next, rest)) = spans.split_first() {
            if next.start == end {
                end = next.end;
            } else if next.end == start {
                start = next.start;
            } else {
                break;
            }
            spans = rest;
        }
        if spans.iter().any(|s| s.start < end && start < s.end) {
            return false;
        }
    }
    true
}

fn check_vm_ipa_overlaps(cfg: &HyperSystemConfig, vm_idx: usize, diags: &mut Vec<Diagnostic>) {
    let vm = &cfg.vms[vm_idx];
    let mut ipa_spans = StackVec::<CompactSpan, 32>::new(EMPTY_SPAN);
    for (mem_idx, reg) in vm.memory.iter().enumerate() {
        if reg.size > 0 {
            if let Some(ipa_end) = reg.guest_end() {
                ipa_spans.push(CompactSpan {
                    start: reg.guest_ipa,
                    end: ipa_end,
                    owner: SpanRef::VmRam(vm_idx as u32, mem_idx as u32),
                });
            }
        }
    }
    for (dev_idx, dev) in vm.passthrough_devices.iter().enumerate() {
        for (mmio_idx, mmio) in dev.mmio_regions.iter().enumerate() {
            if mmio.size > 0 {
                if let Some(ipa_end) = mmio.guest_end() {
                    ipa_spans.push(CompactSpan {
                        start: mmio.guest_ipa,
                        end: ipa_end,
                        owner: SpanRef::VmMmio(vm_idx as u32, dev_idx as u32, mmio_idx as u32),
                    });
                }
            }
        }
    }
    for (ch_idx, ch) in cfg.ivshmem_channels.iter().enumerate() {
        if let Some((start, end)) = ch.peer_ipa_range(&vm.name) {
            ipa_spans.push(CompactSpan {
                start,
                end,
                owner: SpanRef::Ivshmem(ch_idx as u32),
            });
        }
    }
    for (name, start, size) in vm.fixed_mmio_windows(
        &cfg.platform,
        &cfg.ivshmem_channels,
        &cfg.default_sys_reg_acl,
    ) {
        let owner = SpanRef::VmFixed(vm_idx as u32, name);
        if let Some(end) = start.checked_add(size) {
            ipa_spans.push(CompactSpan { start, end, owner });
        } else {
            push_err(
                diags,
                "VDEV_MMIO_OVERFLOW",
                owner.path(),
                format!(
                    "VM '{}' {name} window (base=0x{start:x}, size=0x{size:x}) overflows u64",
                    vm.name
                ),
                "Leave room for the entire virtual device window, including alignment padding.",
            );
        }
    }
    for (dev_idx, dev) in vm.virtio_devices.iter().enumerate() {
        let owner = SpanRef::VmVirtio(vm_idx as u32, dev_idx as u32);
        let start = dev.effective_mmio_base(dev_idx);
        if let Some(end) = start.checked_add(VirtioDeviceConfig::MMIO_SIZE) {
            ipa_spans.push(CompactSpan { start, end, owner });
        } else {
            push_err(
                diags,
                "VIRTIO_MMIO_OVERFLOW",
                owner.path(),
                format!("VirtIO device '{}' register window overflows u64", dev.name),
                "Choose a base address with room for the complete VirtIO MMIO window.",
            );
        }
    }
    // Even an isolated trap must fit the Stage-2 walk selected by VmPartition.
    for span in ipa_spans.as_slice() {
        if span.end > STAGE2_ADDRESS_LIMIT {
            push_err(
                diags,
                "IPA_OUT_OF_RANGE",
                span.owner.path(),
                format!(
                    "VM '{}' {} IPA [0x{:x}, 0x{:x}) exceeds the 48-bit Stage-2 limit",
                    vm.name,
                    span.owner.ipa_label(cfg),
                    span.start,
                    span.end
                ),
                "Keep the entire guest window below 2^48, including alignment padding.",
            );
        }
    }
    if ipa_spans.as_slice().len() <= 16 && disjoint_runs(ipa_spans.as_slice()) {
        return;
    }
    check_span_overlaps(cfg, diags, ipa_spans.as_mut_slice(), true);
}

#[cold]
#[inline(never)]
fn check_pa_overlaps_slow(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>, mmio_count: usize) {
    let est_pa = cfg.hypervisor_reserved_ram.len()
        + cfg.vms.iter().map(|v| v.memory.len()).sum::<usize>()
        + mmio_count
        + cfg.ivshmem_channels.len();
    let mut pa_spans = Vec::with_capacity(est_pa);

    for (idx, reg) in cfg.hypervisor_reserved_ram.iter().enumerate() {
        if reg.size > 0 {
            if let (Some(end), Some(_)) = (reg.host_end(), reg.guest_end()) {
                pa_spans.push(CompactSpan {
                    start: reg.host_pa,
                    end,
                    owner: SpanRef::Hypervisor(idx as u32),
                });
            }
        }
    }
    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        for (mem_idx, reg) in vm.memory.iter().enumerate() {
            if reg.size > 0 {
                if let (Some(end), Some(_)) = (reg.host_end(), reg.guest_end()) {
                    pa_spans.push(CompactSpan {
                        start: reg.host_pa,
                        end,
                        owner: SpanRef::VmRam(vm_idx as u32, mem_idx as u32),
                    });
                }
            }
        }
    }
    for (ch_idx, ch) in cfg.ivshmem_channels.iter().enumerate() {
        if ch.phys_addr != 0 && ch.size > 0 {
            if let Some(end) = ch.phys_addr.checked_add(ch.size) {
                pa_spans.push(CompactSpan {
                    start: ch.phys_addr,
                    end,
                    owner: SpanRef::Ivshmem(ch_idx as u32),
                });
            }
        }
    }

    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        for (dev_idx, dev) in vm.passthrough_devices.iter().enumerate() {
            for (mmio_idx, reg) in dev.mmio_regions.iter().enumerate() {
                if reg.size > 0 {
                    if let (Some(end), Some(_)) = (reg.host_end(), reg.guest_end()) {
                        pa_spans.push(CompactSpan {
                            start: reg.host_pa,
                            end,
                            owner: SpanRef::VmMmio(vm_idx as u32, dev_idx as u32, mmio_idx as u32),
                        });
                    }
                }
            }
        }
    }

    check_span_overlaps(cfg, diags, &mut pa_spans, false);
}

#[derive(Clone, Copy)]
enum IrqOwner<'a> {
    PlatformUart,
    PlatformSmmu,
    VmDev(&'a str, &'a str),
    VmPci(&'a str, &'a str),
    VmExtra(&'a str),
}

impl IrqOwner<'_> {
    #[cold]
    fn describe(self) -> String {
        match self {
            Self::PlatformUart => "platform:uart".to_string(),
            Self::PlatformSmmu => "platform:smmu".to_string(),
            Self::VmDev(vm, dev) => format!("vm:{vm}:{dev}"),
            Self::VmPci(vm, bdf) => format!("vm:{vm}:pci:{bdf}"),
            Self::VmExtra(vm) => format!("vm:{vm}:extra"),
        }
    }
}

/// Stack-allocated 1024-bit IRQ occupancy bitset covering GIC INTIDs `0..=1019`.
#[inline(always)]
fn irq_bitset_test_and_set(bits: &mut [u64; 16], irq: u32) -> bool {
    let word = (irq >> 6) as usize;
    let mask = 1u64 << (irq & 63);
    let was_set = (bits[word] & mask) != 0;
    bits[word] |= mask;
    was_set
}

/// Cold lookup locating the first prior owner of a conflicting physical IRQ for diagnostics.
#[cold]
#[inline(never)]
fn find_first_irq_owner(cfg: &HyperSystemConfig, target_irq: u32) -> String {
    if cfg.platform.uart.irq == target_irq {
        return IrqOwner::PlatformUart.describe();
    }
    if let Some(smmu) = &cfg.platform.smmu {
        if smmu.irqs.contains(&target_irq) {
            return IrqOwner::PlatformSmmu.describe();
        }
    }
    for vm in &cfg.vms {
        for dev in &vm.passthrough_devices {
            if dev.irqs.contains(&target_irq) {
                return IrqOwner::VmDev(vm.name.as_str(), dev.name.as_str()).describe();
            }
        }
        for pci in &vm.pci_devices {
            if pci.irqs.contains(&target_irq) {
                return IrqOwner::VmPci(vm.name.as_str(), pci.bdf.as_str()).describe();
            }
        }
        if vm.extra_irqs.contains(&target_irq) {
            return IrqOwner::VmExtra(vm.name.as_str()).describe();
        }
    }
    "unknown".to_string()
}

fn validate_irqs(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>) {
    let max_irq = cfg.platform.gic.max_spi_irq.min(GIC_MAX_INTID);
    let mut irq_used = [0u64; 16];

    if cfg.platform.uart.irq != 0 {
        let uirq = cfg.platform.uart.irq;
        if !(GIC_SPI_BASE..=max_irq).contains(&uirq) {
            push_err(
                diags,
                "IRQ_OUT_OF_RANGE",
                "platform.uart.irq",
                format!(
                    "Platform UART IRQ {uirq} is outside valid GIC SPI range [{GIC_SPI_BASE}..={max_irq}]"
                ),
                "Assign a valid GIC SPI interrupt (>= 32 and <= max_spi_irq) to platform.uart.irq.",
            );
        } else {
            irq_bitset_test_and_set(&mut irq_used, uirq);
        }
    }
    if let Some(smmu) = &cfg.platform.smmu {
        for (idx, &irq) in smmu.irqs.iter().enumerate() {
            if !(GIC_SPI_BASE..=max_irq).contains(&irq) {
                push_err(
                    diags,
                    "IRQ_OUT_OF_RANGE",
                    format!("platform.smmu.irqs[{idx}]"),
                    format!(
                        "Platform SMMU IRQ {irq} is outside valid GIC SPI range [{GIC_SPI_BASE}..={max_irq}]"
                    ),
                    "Assign valid GIC SPI interrupts (>= 32 and <= max_spi_irq) to platform.smmu.irqs.",
                );
            } else if irq_bitset_test_and_set(&mut irq_used, irq) {
                push_err(
                    diags,
                    "IRQ_CONFLICT",
                    format!("platform.smmu.irqs[{idx}]"),
                    format!(
                        "Physical IRQ {irq} conflict between {} and platform:smmu",
                        find_first_irq_owner(cfg, irq)
                    ),
                    "Assign each physical SPI interrupt exclusively to a single VM or platform driver.",
                );
            }
        }
    }

    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        for (dev_idx, dev) in vm.passthrough_devices.iter().enumerate() {
            for (irq_idx, &irq) in dev.irqs.iter().enumerate() {
                if irq < GIC_SPI_BASE || irq > max_irq {
                    report_vm_irq_oob(
                        diags,
                        irq,
                        max_irq,
                        IrqOwner::VmDev(vm.name.as_str(), dev.name.as_str()),
                        format!("vms[{vm_idx}].passthrough_devices[{dev_idx}].irqs[{irq_idx}]"),
                    );
                } else if irq_bitset_test_and_set(&mut irq_used, irq) {
                    report_vm_irq_conflict(
                        cfg,
                        diags,
                        irq,
                        IrqOwner::VmDev(vm.name.as_str(), dev.name.as_str()),
                        format!("vms[{vm_idx}].passthrough_devices[{dev_idx}].irqs[{irq_idx}]"),
                    );
                }
            }
        }
        for (pci_idx, pci) in vm.pci_devices.iter().enumerate() {
            for (irq_idx, &irq) in pci.irqs.iter().enumerate() {
                if irq < GIC_SPI_BASE || irq > max_irq {
                    report_vm_irq_oob(
                        diags,
                        irq,
                        max_irq,
                        IrqOwner::VmPci(vm.name.as_str(), pci.bdf.as_str()),
                        format!("vms[{vm_idx}].pci_devices[{pci_idx}].irqs[{irq_idx}]"),
                    );
                } else if irq_bitset_test_and_set(&mut irq_used, irq) {
                    report_vm_irq_conflict(
                        cfg,
                        diags,
                        irq,
                        IrqOwner::VmPci(vm.name.as_str(), pci.bdf.as_str()),
                        format!("vms[{vm_idx}].pci_devices[{pci_idx}].irqs[{irq_idx}]"),
                    );
                }
            }
        }
        for (extra_idx, &irq) in vm.extra_irqs.iter().enumerate() {
            if irq < GIC_SPI_BASE || irq > max_irq {
                report_vm_irq_oob(
                    diags,
                    irq,
                    max_irq,
                    IrqOwner::VmExtra(vm.name.as_str()),
                    format!("vms[{vm_idx}].extra_irqs[{extra_idx}]"),
                );
            } else if irq_bitset_test_and_set(&mut irq_used, irq) {
                report_vm_irq_conflict(
                    cfg,
                    diags,
                    irq,
                    IrqOwner::VmExtra(vm.name.as_str()),
                    format!("vms[{vm_idx}].extra_irqs[{extra_idx}]"),
                );
            }
        }
    }
}

/// Physical ownership is global, but each guest has its own interrupt controller.
/// Reserve the fixed routes before checking the configurable VirtIO lines.
fn validate_virtual_irqs(cfg: &HyperSystemConfig, diags: &mut Vec<Diagnostic>) {
    let max_irq = cfg.platform.gic.max_spi_irq.min(GIC_MAX_INTID);
    let valid = GIC_SPI_BASE..=max_irq;
    for (vm_idx, vm) in cfg.vms.iter().enumerate() {
        let mut used = [0u64; 16];
        for irq in vm.routed_irqs(cfg.platform.uart.irq) {
            if valid.contains(&irq) {
                irq_bitset_test_and_set(&mut used, irq);
            }
        }
        let mut check = |irq: u32, name: &str, path: &dyn Fn() -> String| {
            if !valid.contains(&irq) {
                push_err(
                    diags,
                    "VIRTUAL_IRQ_OUT_OF_RANGE",
                    path(),
                    format!(
                        "VM '{}' device '{name}' IRQ {irq} is outside the guest SPI range [{GIC_SPI_BASE}..={max_irq}]",
                        vm.name
                    ),
                    "Use a supported SPI or reduce the number of doorbells mounted by this VM.",
                );
            } else if irq_bitset_test_and_set(&mut used, irq) {
                push_err(
                    diags,
                    "VIRTUAL_IRQ_CONFLICT",
                    path(),
                    format!("VM '{}' device '{name}' conflicts with another guest IRQ {irq}", vm.name),
                    "Assign distinct SPIs to virtual devices and identity-routed interrupts within this VM.",
                );
            }
        };
        for (channel, peer, irq) in vm.doorbells(&cfg.ivshmem_channels) {
            check(irq, &cfg.ivshmem_channels[channel].name, &|| {
                format!("ivshmem_channels[{channel}].peers[{peer}]")
            });
        }
        for (index, dev) in vm.virtio_devices.iter().enumerate() {
            check(dev.effective_irq(index), &dev.name, &|| {
                format!("vms[{vm_idx}].virtio_devices[{index}].irq")
            });
        }
    }
}

#[cold]
#[inline(never)]
fn report_vm_irq_oob(
    diags: &mut Vec<Diagnostic>,
    irq: u32,
    max_irq: u32,
    owner: IrqOwner<'_>,
    path: String,
) {
    push_err(
        diags,
        "IRQ_OUT_OF_RANGE",
        path,
        format!(
            "Passthrough IRQ {irq} ({}) is outside valid GIC SPI range [{GIC_SPI_BASE}..={max_irq}]",
            owner.describe()
        ),
        "Passthrough hardware interrupts must be valid GIC SPIs (>= 32 and <= max_spi_irq).",
    );
}

#[cold]
#[inline(never)]
fn report_vm_irq_conflict(
    cfg: &HyperSystemConfig,
    diags: &mut Vec<Diagnostic>,
    irq: u32,
    owner: IrqOwner<'_>,
    path: String,
) {
    push_err(
        diags,
        "IRQ_CONFLICT",
        path,
        format!(
            "Physical IRQ {irq} conflict between {} and {}",
            find_first_irq_owner(cfg, irq),
            owner.describe()
        ),
        "Assign each physical SPI interrupt exclusively to a single VM or platform driver.",
    );
}

#[derive(Clone, Copy)]
enum BdfOwner<'a> {
    Pci(&'a str),
    Ivshmem(&'a str),
}

impl BdfOwner<'_> {
    #[cold]
    fn describe(self) -> String {
        match self {
            Self::Pci(bdf) => format!("pci:{bdf}"),
            Self::Ivshmem(ch) => format!("ivshmem:{ch}"),
        }
    }
}

#[derive(Clone, Copy)]
struct VmBdfEntry<'a> {
    vm_idx: u32,
    bdf: u16,
    owner: BdfOwner<'a>,
}

const EMPTY_BDF_ENTRY: VmBdfEntry<'static> = VmBdfEntry {
    vm_idx: 0,
    bdf: 0,
    owner: BdfOwner::Pci(""),
};

struct SmallBdfs<'a>(StackVec<VmBdfEntry<'a>, 32>);

impl<'a> SmallBdfs<'a> {
    #[inline]
    fn new() -> Self {
        Self(StackVec::new(EMPTY_BDF_ENTRY))
    }

    #[inline]
    fn find(&self, vm_idx: u32, bdf: u16) -> Option<BdfOwner<'a>> {
        self.0
            .as_slice()
            .iter()
            .find(|e| e.vm_idx == vm_idx && e.bdf == bdf)
            .map(|e| e.owner)
    }

    #[inline]
    fn push(&mut self, entry: VmBdfEntry<'a>) {
        self.0.push(entry);
    }
}

fn validate_ivshmem_and_bdfs<'a>(
    cfg: &'a HyperSystemConfig,
    vm_names: &VmNameIndex<'a>,
    diags: &mut Vec<Diagnostic>,
) {
    let has_pci = cfg.vms.iter().any(|v| !v.pci_devices.is_empty());
    let has_ivshmem = !cfg.ivshmem_channels.is_empty();
    if !has_pci && !has_ivshmem {
        return;
    }

    let mut vm_bdfs = SmallBdfs::new();

    if has_pci {
        // Track physical PCI BDF ownership globally across all VMs.
        let mut phys_bdfs: Vec<(u16, usize)> = Vec::new();
        for (vm_idx, vm) in cfg.vms.iter().enumerate() {
            for (pci_idx, pci) in vm.pci_devices.iter().enumerate() {
                // 1. Validate physical PCI BDF format & global exclusivity.
                match parse_bdf(&pci.bdf) {
                    Some(phys_bdf) => {
                        if let Some(&(_, prev_vm_idx)) =
                            phys_bdfs.iter().find(|&&(b, _)| b == phys_bdf)
                        {
                            push_err(
                                diags,
                                "PCI_PHYS_BDF_CONFLICT",
                                format!("vms[{vm_idx}].pci_devices[{pci_idx}].bdf"),
                                format!(
                                    "Physical PCI device '{}' assigned to VM '{}' is already assigned to VM '{}'",
                                    pci.bdf, vm.name, cfg.vms[prev_vm_idx].name
                                ),
                                "Assign each physical PCIe BDF exclusively to a single VM.",
                            );
                        } else {
                            phys_bdfs.push((phys_bdf, vm_idx));
                        }
                    }
                    None => {
                        push_err(
                            diags,
                            "BDF_INVALID",
                            format!("vms[{vm_idx}].pci_devices[{pci_idx}].bdf"),
                            format!("Invalid physical PCI BDF '{}' in VM '{}'", pci.bdf, vm.name),
                            "Use canonical BB:DD.F hex notation (e.g. 00:02.0).",
                        );
                    }
                }

                // 2. Validate virtual BDF (vbdf or fallback to bdf) per-VM uniqueness.
                let vbdf_str = pci.vbdf.as_deref().unwrap_or(&pci.bdf);
                match parse_bdf(vbdf_str) {
                    Some(bdf) => {
                        if let Some(prev) = vm_bdfs.find(vm_idx as u32, bdf) {
                            push_err(
                                diags,
                                "BDF_COLLISION",
                                format!("vms[{vm_idx}].pci_devices[{pci_idx}].bdf"),
                                format!(
                                    "VM '{}' has duplicate virtual PCI BDF '{}' (collides with {})",
                                    vm.name,
                                    vbdf_str,
                                    prev.describe()
                                ),
                                "Assign distinct bus:device.function addresses within each VM.",
                            );
                        } else {
                            vm_bdfs.push(VmBdfEntry {
                                vm_idx: vm_idx as u32,
                                bdf,
                                owner: BdfOwner::Pci(pci.bdf.as_str()),
                            });
                        }
                    }
                    None if pci.vbdf.is_some() => {
                        push_err(
                            diags,
                            "BDF_INVALID",
                            format!("vms[{vm_idx}].pci_devices[{pci_idx}].vbdf"),
                            format!("Invalid virtual PCI BDF '{vbdf_str}' in VM '{}'", vm.name),
                            "Use canonical BB:DD.F hex notation (e.g. 00:02.0).",
                        );
                    }
                    None => {}
                }
            }
        }
    }

    let mut seen_channels_large: BTreeMap<&str, usize> = BTreeMap::new();
    let use_channel_map = cfg.ivshmem_channels.len() > 16;

    for (ch_idx, ch) in cfg.ivshmem_channels.iter().enumerate() {
        if ch.name.trim().is_empty() {
            push_err(
                diags,
                "IVSHMEM_EMPTY_NAME",
                format!("ivshmem_channels[{ch_idx}].name"),
                "IVSHMEM channel name must not be empty",
                "Provide a unique channel name.",
            );
        } else {
            let dup_prev = if use_channel_map {
                seen_channels_large.insert(ch.name.as_str(), ch_idx)
            } else {
                cfg.ivshmem_channels[..ch_idx]
                    .iter()
                    .position(|prev| prev.name == ch.name)
            };
            if let Some(prev_idx) = dup_prev {
                push_err(
                    diags,
                    "IVSHMEM_DUPLICATE_NAME",
                    format!("ivshmem_channels[{ch_idx}].name"),
                    format!(
                        "Duplicate IVSHMEM channel name '{}' (already defined at ivshmem_channels[{prev_idx}])",
                        ch.name
                    ),
                    "Give each IVSHMEM channel a unique name.",
                );
            }
        }

        if ch.size == 0 || ch.size & (PAGE_SIZE_4K - 1) != 0 {
            push_err(
                diags,
                "IVSHMEM_UNALIGNED_SIZE",
                format!("ivshmem_channels[{ch_idx}].size"),
                format!(
                    "IVSHMEM channel '{}' size 0x{:x} must be non-zero and 4 KiB aligned",
                    ch.name, ch.size
                ),
                "Set IVSHMEM size to a non-zero multiple of 4096 bytes.",
            );
        }
        if !ch.peers.is_empty() && ch.size > IvshmemChannelConfig::MAX_BAR2_SIZE {
            push_err(
                diags,
                "IVSHMEM_BAR2_TOO_LARGE",
                format!("ivshmem_channels[{ch_idx}].size"),
                format!(
                    "IVSHMEM channel '{}' exceeds the 2 GiB PCI BAR2 limit",
                    ch.name
                ),
                "Use at most 2 GiB per mounted channel.",
            );
        }
        let alignment = ch.bar2_alignment();
        if ch.phys_addr & (alignment - 1) != 0 {
            push_err(
                diags,
                "IVSHMEM_UNALIGNED_PA",
                format!("ivshmem_channels[{ch_idx}].phys_addr"),
                format!(
                    "IVSHMEM channel '{}' phys_addr 0x{:x} requires 0x{alignment:x} alignment",
                    ch.name, ch.phys_addr
                ),
                "Use a page-aligned address matching the mounted PCI BAR2 size mask, or 0 for automatic allocation.",
            );
        }
        if ch.phys_addr != 0 && ch.phys_addr.checked_add(ch.size).is_none() {
            push_err(
                diags,
                "IVSHMEM_PA_OVERFLOW",
                format!("ivshmem_channels[{ch_idx}].phys_addr"),
                format!(
                    "IVSHMEM channel '{}' phys_addr 0x{:x} + size 0x{:x} overflows u64",
                    ch.name, ch.phys_addr, ch.size
                ),
                "Choose a valid 4 KiB-aligned phys_addr and size that fit within 64 bits.",
            );
        } else if ch.phys_addr.checked_add(ch.bar2_window_size()).is_none() {
            push_err(
                diags,
                "IVSHMEM_BAR2_OVERFLOW",
                format!("ivshmem_channels[{ch_idx}].phys_addr"),
                format!(
                    "IVSHMEM channel '{}' PCI BAR2 window overflows u64",
                    ch.name
                ),
                "Choose a lower aligned address with room for the full power-of-two PCI window.",
            );
        }

        if ch.peers.len() < 2 {
            push_warn(
                diags,
                "IVSHMEM_FEW_PEERS",
                format!("ivshmem_channels[{ch_idx}].peers"),
                format!(
                    "IVSHMEM channel '{}' has {} peer(s); at least 2 peers are typical for IPC",
                    ch.name,
                    ch.peers.len()
                ),
                "Attach at least two VMs to share memory via IVSHMEM.",
            );
        }

        let mut channel_peer_mask: u128 = 0;
        let mut channel_peer_high: Vec<usize> = Vec::new();

        for (peer_idx, peer) in ch.peers.iter().enumerate() {
            let Some(vm_idx) = vm_names.get(peer.vm_name.as_str()) else {
                push_err(
                    diags,
                    "IVSHMEM_UNKNOWN_VM",
                    format!("ivshmem_channels[{ch_idx}].peers[{peer_idx}].vm_name"),
                    format!(
                        "IVSHMEM channel '{}' references unknown VM '{}'",
                        ch.name, peer.vm_name
                    ),
                    "Reference an existing VM name defined in config.vms.",
                );
                continue;
            };

            let dup_peer_vm = if vm_idx < 128 {
                let bit = 1u128 << vm_idx;
                let was_set = (channel_peer_mask & bit) != 0;
                channel_peer_mask |= bit;
                was_set
            } else if channel_peer_high.contains(&vm_idx) {
                true
            } else {
                channel_peer_high.push(vm_idx);
                false
            };

            if dup_peer_vm {
                push_err(
                    diags,
                    "IVSHMEM_DUPLICATE_PEER_VM",
                    format!("ivshmem_channels[{ch_idx}].peers[{peer_idx}].vm_name"),
                    format!(
                        "IVSHMEM channel '{}' attaches VM '{}' multiple times",
                        ch.name, peer.vm_name
                    ),
                    "List each participating VM at most once per IVSHMEM channel.",
                );
            }

            match parse_bdf(&peer.bdf) {
                Some(bdf) => {
                    if !cfg.platform.ecam_contains_bdf(bdf) {
                        push_err(
                            diags,
                            "IVSHMEM_BDF_OUT_OF_RANGE",
                            format!("ivshmem_channels[{ch_idx}].peers[{peer_idx}].bdf"),
                            format!(
                                "VM '{}' cannot access IVSHMEM '{}' BDF '{}' in its 0x{:x}-byte virtual ECAM",
                                peer.vm_name, ch.name, peer.bdf, cfg.platform.virtual_ecam().1
                            ),
                            "Choose a free BDF whose entire 4 KiB function page fits in the guest ECAM.",
                        );
                    }
                    if let Some(prev) = vm_bdfs.find(vm_idx as u32, bdf) {
                        push_err(
                            diags,
                            "IVSHMEM_BDF_COLLISION",
                            format!("ivshmem_channels[{ch_idx}].peers[{peer_idx}].bdf"),
                            format!(
                                "IVSHMEM channel '{}' peer VM '{}' BDF '{}' collides with {}",
                                ch.name,
                                peer.vm_name,
                                peer.bdf,
                                prev.describe()
                            ),
                            "Choose a distinct virtual PCI BDF for each IVSHMEM/PCI device in the same VM.",
                        );
                    } else {
                        vm_bdfs.push(VmBdfEntry {
                            vm_idx: vm_idx as u32,
                            bdf,
                            owner: BdfOwner::Ivshmem(ch.name.as_str()),
                        });
                    }
                }
                None => {
                    push_err(
                        diags,
                        "IVSHMEM_INVALID_BDF",
                        format!("ivshmem_channels[{ch_idx}].peers[{peer_idx}].bdf"),
                        format!(
                            "IVSHMEM channel '{}' peer VM '{}' has invalid BDF '{}'",
                            ch.name, peer.vm_name, peer.bdf
                        ),
                        "Use canonical BB:DD.F hex notation (e.g. 00:02.0).",
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disjoint_runs_agree_with_pairwise_half_open_intersections() {
        // All ordered 4-tuples of nonempty intervals on six boundaries,
        // including reversed runs, duplicates, gaps and contained windows.
        let intervals: Vec<_> = (0..5)
            .flat_map(|start| {
                ((start + 1)..=5).map(move |end| CompactSpan {
                    start,
                    end,
                    ..EMPTY_SPAN
                })
            })
            .collect();
        for mut case in 0..intervals.len().pow(4) {
            let mut spans = [EMPTY_SPAN; 4];
            for span in &mut spans {
                *span = intervals[case % intervals.len()];
                case /= intervals.len();
            }
            let expected = spans.iter().enumerate().all(|(i, a)| {
                spans[..i]
                    .iter()
                    .all(|b| a.start.max(b.start) >= a.end.min(b.end))
            });
            assert_eq!(
                disjoint_runs(&spans),
                expected,
                "{:?}",
                spans.map(|s| (s.start, s.end))
            );
        }
    }
}
