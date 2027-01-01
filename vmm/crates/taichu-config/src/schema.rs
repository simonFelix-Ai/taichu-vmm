// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// Standard ARMv8-A 4 KiB page size used for alignment checks.
pub const PAGE_SIZE_4K: u64 = 4096;

/// Exclusive upper bound for Stage-2 input IPAs and mapped output PAs.
pub(crate) const STAGE2_ADDRESS_LIMIT: u64 = 1 << 48;

/// Maximum GICv3/v2 hardware interrupt ID supported by Taichu (`0..=1019` for SPI/PPI/SGI).
pub const GIC_MAX_INTID: u32 = 1019;

/// First GIC Shared Peripheral Interrupt (SPI) INTID.
pub const GIC_SPI_BASE: u32 = 32;

/// First GIC Private Peripheral Interrupt (PPI) INTID.
pub const GIC_PPI_BASE: u32 = 16;

/// Metadata describing a built-in board preset.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BoardPresetInfo {
    pub id: String,
    pub name: String,
    pub soc: String,
    pub cpu_arch: String,
    pub cpu_count: u32,
    pub ram_mib: u64,
    pub gic_version: GicVersion,
    pub description: String,
}

/// Top-level Taichu system configuration (single source of truth).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct HyperSystemConfig {
    pub signature: String,
    pub revision: u32,
    pub board_name: String,
    pub tick_rate_hz: u32,
    pub debug_level: u32,
    pub platform: HardwarePlatform,
    pub hypervisor_reserved_ram: Vec<MemoryRegion>,
    pub vms: Vec<VmConfig>,
    pub ivshmem_channels: Vec<IvshmemChannelConfig>,
    pub default_sys_reg_acl: Vec<SysRegAcl>,
    pub boot_metadata: BootMetadata,
}

impl Default for HyperSystemConfig {
    fn default() -> Self {
        Self {
            signature: "hyper1_system_config".to_string(),
            revision: 1,
            board_name: "custom".to_string(),
            tick_rate_hz: 1000,
            debug_level: 3,
            platform: HardwarePlatform::default(),
            hypervisor_reserved_ram: Vec::new(),
            vms: Vec::new(),
            ivshmem_channels: Vec::new(),
            default_sys_reg_acl: Vec::new(),
            boot_metadata: BootMetadata::default(),
        }
    }
}

/// Bootloader metadata imported from board XML or board preset.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct BootMetadata {
    pub load_addr: u64,
    pub load_path: String,
    pub bootarg_node: String,
}

/// Physical SoC / board hardware description.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct HardwarePlatform {
    pub compatible: String,
    pub cpu_compatible: String,
    pub cpu_count: u32,
    pub cpu_mpidrs: Vec<u64>,
    pub ram_regions: Vec<MemoryRegion>,
    pub uart: UartConfig,
    pub gic: GicConfig,
    pub timer: TimerIrqs,
    pub smmu: Option<SmmuConfig>,
    pub pci_ranges: Vec<PciHostRange>,
    pub vdev_bus_base: u64,
    pub vdev_bus_size: u64,
}

impl HardwarePlatform {
    pub const DEFAULT_ECAM_BASE: u64 = 0xb000_0000;
    pub const DEFAULT_ECAM_SIZE: u64 = 0x0100_0000;

    /// Guest ECAM base and length for VMs with PCI or IVSHMEM endpoints.
    pub fn virtual_ecam(&self) -> (u64, u64) {
        self.pci_ranges
            .first()
            .map_or((Self::DEFAULT_ECAM_BASE, Self::DEFAULT_ECAM_SIZE), |r| {
                (r.cfg_base, r.cfg_size.max(0x10_0000))
            })
    }

    /// Vpci decodes the packed BDF from offset bits 27:12. The whole
    /// function page must be accessible, including on a truncated last bus.
    pub fn ecam_contains_bdf(&self, packed: u16) -> bool {
        (u64::from(packed) + 1) * PAGE_SIZE_4K <= self.virtual_ecam().1
    }

    /// Guest base and length of the contiguous 32-bit IVSHMEM doorbell BARs.
    /// Keep the legacy guest address when the ECAM host has no suitable space.
    pub fn ivshmem_bar0_window(&self, mounts: usize) -> (u64, u64) {
        let size = (mounts as u64).saturating_mul(IvshmemChannelConfig::BAR0_SIZE);
        let bar = self.pci_ranges.first().and_then(|host| {
            host.bar_spaces.iter().find(|bar| {
                bar.attr == MemAttr::Device
                    && !bar.read_only
                    && bar.guest_ipa != 0
                    && bar.guest_ipa % PAGE_SIZE_4K == 0
                    && bar.size >= size
                    && bar.host_end().is_some()
                    && bar.guest_end().is_some_and(|end| end <= 1u64 << 32)
            })
        });
        (
            bar.map_or(IvshmemChannelConfig::bar0_base(0), |b| b.guest_ipa),
            size,
        )
    }
}

impl Default for HardwarePlatform {
    fn default() -> Self {
        Self {
            compatible: "linux,dummy-virt".to_string(),
            cpu_compatible: "arm,cortex-a53".to_string(),
            cpu_count: 4,
            cpu_mpidrs: alloc::vec![0, 1, 2, 3],
            ram_regions: Vec::new(),
            uart: UartConfig::default(),
            gic: GicConfig::default(),
            timer: TimerIrqs::default(),
            smmu: None,
            pci_ranges: Vec::new(),
            vdev_bus_base: 0x50_0000_0000,
            vdev_bus_size: 0x1_0000_0000,
        }
    }
}

/// Supported physical UART hardware types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum UartKind {
    Pl011,
    Dw8250,
    Ns16550,
}

/// Physical console UART configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct UartConfig {
    pub kind: UartKind,
    pub base_addr: u64,
    pub size: u64,
    pub irq: u32,
    pub clock_hz: u32,
    pub baud_rate: u32,
    pub reg_shift: u8,
    pub reg_io_width: u8,
}

impl Default for UartConfig {
    fn default() -> Self {
        Self {
            kind: UartKind::Pl011,
            base_addr: 0x0900_0000,
            size: PAGE_SIZE_4K,
            irq: 33,
            clock_hz: 24_000_000,
            baud_rate: 115_200,
            reg_shift: 0,
            reg_io_width: 4,
        }
    }
}

/// ARM GIC architecture version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum GicVersion {
    V2,
    V3,
    V4,
}

/// ARM GICv2 / GICv3 physical MMIO & IRQ range configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct GicConfig {
    pub version: GicVersion,
    pub gicd_base: u64,
    pub gicd_size: u64,
    pub gicr_base: u64,
    pub gicr_size: u64,
    pub gits_base: u64,
    pub gits_size: u64,
    pub gicc_base: u64,
    pub gicc_size: u64,
    pub gich_base: u64,
    pub gich_size: u64,
    pub gicv_base: u64,
    pub gicv_size: u64,
    pub maintenance_irq: u32,
    pub max_spi_irq: u32,
}

impl Default for GicConfig {
    fn default() -> Self {
        Self {
            version: GicVersion::V3,
            gicd_base: 0x0800_0000,
            gicd_size: 0x1_0000,
            gicr_base: 0x080a_0000,
            gicr_size: 0xf6_0000,
            gits_base: 0x0808_0000,
            gits_size: 0x2_0000,
            gicc_base: 0,
            gicc_size: 0,
            gich_base: 0,
            gich_size: 0,
            gicv_base: 0,
            gicv_size: 0,
            maintenance_irq: 25,
            max_spi_irq: 287,
        }
    }
}

/// ARM Generic Timer PPI interrupt IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct TimerIrqs {
    pub phys_secure: u32,
    pub phys_nonsecure: u32,
    pub virt: u32,
    pub hyp: u32,
}

impl Default for TimerIrqs {
    fn default() -> Self {
        Self {
            phys_secure: 29,
            phys_nonsecure: 30,
            virt: 27,
            hyp: 26,
        }
    }
}

/// SMMUv3 / IOMMU controller configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct SmmuConfig {
    pub compatible: String,
    pub base_addr: u64,
    pub size: u64,
    pub irqs: Vec<u32>,
}

/// PCIe host bridge bus & MMIO configuration (for passthrough resolution).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct PciHostRange {
    pub bus_start: u8,
    pub bus_end: u8,
    pub cfg_base: u64,
    pub cfg_size: u64,
    pub apb_base: u64,
    pub apb_size: u64,
    pub bar_spaces: Vec<MemoryRegion>,
    pub bridge_bdfs: Vec<String>,
}

/// Taichu VM privilege / role classification (`enum vmk_vm_type` in `vmk_vm.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum VmType {
    /// Standalone kernel / RTOS / Linux partition (`VMK_KERNEL_VM = 1`).
    Kernel = 1,
    /// Privileged service VM hosting VirtIO backends (`VMK_SERVICE_VM = 2`).
    Service = 2,
    /// Unprivileged user guest VM (`VMK_USER_VM = 3`).
    User = 3,
}

/// vCPU scheduler policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum SchedPolicy {
    StaticPriority = 0,
    RoundRobin = 1,
    RateMonotonic = 2,
}

/// Stage-2 memory attribute classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum MemAttr {
    NormalWriteBack,
    NormalNonCacheable,
    Device,
}

/// Physical/guest-physical memory or MMIO region.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct MemoryRegion {
    pub name: String,
    pub guest_ipa: u64,
    pub host_pa: u64,
    pub size: u64,
    pub attr: MemAttr,
    pub read_only: bool,
}

impl MemoryRegion {
    /// Creates a read-write normal RAM region with 1:1 IPA=PA mapping by default.
    pub fn ram(name: impl Into<String>, addr: u64, size: u64) -> Self {
        Self {
            name: name.into(),
            guest_ipa: addr,
            host_pa: addr,
            size,
            attr: MemAttr::NormalWriteBack,
            read_only: false,
        }
    }

    /// Creates a read-write device MMIO region with 1:1 IPA=PA mapping by default.
    pub fn mmio(name: impl Into<String>, addr: u64, size: u64) -> Self {
        Self {
            name: name.into(),
            guest_ipa: addr,
            host_pa: addr,
            size,
            attr: MemAttr::Device,
            read_only: false,
        }
    }

    /// Returns the exclusive host physical end address, checking for overflow.
    pub fn host_end(&self) -> Option<u64> {
        self.host_pa.checked_add(self.size)
    }

    /// Returns the exclusive guest IPA end address, checking for overflow.
    pub fn guest_end(&self) -> Option<u64> {
        self.guest_ipa.checked_add(self.size)
    }
}

/// Platform MMIO device passed through directly to a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct PassthroughDevice {
    pub name: String,
    pub compatible: String,
    pub mmio_regions: Vec<MemoryRegion>,
    pub irqs: Vec<u32>,
    pub sys_reg_acls: Vec<SysRegAcl>,
}

/// Mediated register bitmask ACL rule (CRU / PMUCRU / GRF / PMU).
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct SysRegAcl {
    pub name: String,
    pub reg_addr: u64,
    pub write_mask: u64,
    pub set_only_mask: u64,
    pub clear_only_mask: u64,
    pub cache_value: u64,
}

impl SysRegAcl {
    /// Exclusive page boundary after an 8-byte register access.
    #[inline]
    pub(crate) fn page_end(addr: u64) -> Option<u64> {
        let last_page = addr.checked_add(7)? & !(PAGE_SIZE_4K - 1);
        last_page.checked_add(PAGE_SIZE_4K)
    }

    /// Base and length of the single Vsyscfg window covering all 8-byte accesses.
    /// Returns None for empty rules or an unrepresentable exclusive end.
    pub fn mmio_window<'a>(rules: impl IntoIterator<Item = &'a Self>) -> Option<(u64, u64)> {
        let mut addresses = rules.into_iter().map(|rule| rule.reg_addr);
        let first = addresses.next()?;
        let (low, high) = addresses.fold((first, first), |(lo, hi), addr| {
            (lo.min(addr), hi.max(addr))
        });
        let base = low & !(PAGE_SIZE_4K - 1);
        Some((base, Self::page_end(high)? - base))
    }
}

/// PCIe endpoint device passed through to a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct PciPassthroughConfig {
    pub bdf: String,
    pub vbdf: Option<String>,
    pub description: String,
    pub iommu_stream_ids: Vec<u32>,
    pub irqs: Vec<u32>,
}

/// VirtIO paravirtual device types supported by Taichu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum VirtioDeviceKind {
    Blk,
    Net,
    Console,
    Rng,
    Gpu,
}

/// VirtIO device configuration attached to a VM.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct VirtioDeviceConfig {
    pub name: String,
    pub kind: VirtioDeviceKind,
    pub backend_path: String,
    pub mmio_base: Option<u64>,
    pub irq: Option<u32>,
    pub mac_addr: Option<String>,
}

impl VirtioDeviceConfig {
    /// Length of the register window trapped by the VirtIO MMIO device model.
    pub const MMIO_SIZE: u64 = 0x200;

    pub(crate) fn default_mmio_base(index: usize) -> u64 {
        0x0a00_0000u64.saturating_add((index as u64).saturating_mul(PAGE_SIZE_4K))
    }

    /// Guest address used by both the validator and the runtime device bus.
    pub fn effective_mmio_base(&self, index: usize) -> u64 {
        self.mmio_base
            .unwrap_or_else(|| Self::default_mmio_base(index))
    }

    /// Virtual SPI assigned to this device in its VM's VirtIO list.
    pub fn effective_irq(&self, index: usize) -> u32 {
        self.irq
            .unwrap_or_else(|| 72u32.saturating_add(index.try_into().unwrap_or(u32::MAX)))
    }
}

/// Guest OS boot images and command-line metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct VmOsImages {
    pub os_name: String,
    pub bootargs: String,
    pub kernel_load_pa: u64,
    pub kernel_entry_ipa: u64,
    pub kernel_size: u64,
    pub dtb_load_pa: u64,
    pub dtb_entry_ipa: u64,
    pub dtb_size: u64,
    pub ramdisk_load_pa: u64,
    pub ramdisk_entry_ipa: u64,
    pub ramdisk_size: u64,
}

/// Complete Virtual Machine configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct VmConfig {
    pub id: u16,
    pub name: String,
    pub vm_type: VmType,
    pub real_time: bool,
    pub one_to_one_map: bool,
    pub priority: u32,
    pub sched_policy: SchedPolicy,
    pub time_slice_us: u32,
    pub vcpu_count: u32,
    pub vcpu_affinity: Vec<u32>,
    pub exclusive_cpus: bool,
    pub memory: Vec<MemoryRegion>,
    pub passthrough_devices: Vec<PassthroughDevice>,
    pub pci_devices: Vec<PciPassthroughConfig>,
    pub virtio_devices: Vec<VirtioDeviceConfig>,
    pub extra_irqs: Vec<u32>,
    pub virtual_pl011: bool,
    pub os_images: VmOsImages,
}

impl VmConfig {
    /// Identity-routed physical interrupts and the optional emulated UART
    /// share the guest SPI space with the doorbells and VirtIO devices.
    pub(crate) fn routed_irqs(&self, uart_irq: u32) -> impl Iterator<Item = u32> + '_ {
        self.passthrough_devices
            .iter()
            .flat_map(|dev| &dev.irqs)
            .chain(&self.extra_irqs)
            .copied()
            .chain(self.virtual_pl011.then_some(uart_irq))
    }

    /// Channel and peer indices for diagnostics, plus the VM-local doorbell IRQ.
    pub(crate) fn doorbells<'a>(
        &'a self,
        channels: &'a [IvshmemChannelConfig],
    ) -> impl Iterator<Item = (usize, usize, u32)> + 'a {
        channels
            .iter()
            .enumerate()
            .filter_map(|(index, ch)| {
                let peer = ch.peers.iter().position(|p| p.vm_name == self.name)?;
                Some((index, peer))
            })
            .enumerate()
            .map(|(mount, (i, p))| (i, p, IvshmemChannelConfig::doorbell_irq(mount)))
    }

    /// Name, guest base and effective size of each fixed virtual device.
    /// Keep the size intact so the caller can detect an overflowing end.
    #[inline]
    pub(crate) fn fixed_mmio_windows(
        &self,
        platform: &HardwarePlatform,
        channels: &[IvshmemChannelConfig],
        default_acls: &[SysRegAcl],
    ) -> impl Iterator<Item = (&'static str, u64, u64)> {
        let mounts = channels.iter().filter(|ch| ch.has_peer(&self.name)).count();
        let gic = &platform.gic;
        let uart = platform.uart.base_addr;
        let (ecam, size) = platform.virtual_ecam();
        let device_acls = self
            .passthrough_devices
            .iter()
            .flat_map(|dev| &dev.sys_reg_acls);
        let syscfg = SysRegAcl::mmio_window(default_acls.iter().chain(device_acls));
        [
            (gic.gicd_size != 0).then_some(("vGICD", gic.gicd_base, gic.gicd_size)),
            (gic.gicr_size != 0).then_some(("vGICR", gic.gicr_base, gic.gicr_size)),
            syscfg.map(|(base, size)| ("Vsyscfg", base, size)),
            self.virtual_pl011.then_some(("vPL011", uart, PAGE_SIZE_4K)),
            (mounts > 0 || !self.pci_devices.is_empty()).then_some(("vPCI ECAM", ecam, size)),
            (mounts > 0).then(|| {
                let (base, size) = platform.ivshmem_bar0_window(mounts);
                ("IVSHMEM BAR0", base, size)
            }),
        ]
        .into_iter()
        .flatten()
    }
}

impl Default for VmConfig {
    fn default() -> Self {
        Self {
            id: 0,
            name: "vm0".to_string(),
            vm_type: VmType::Kernel,
            real_time: false,
            one_to_one_map: true,
            priority: 100,
            sched_policy: SchedPolicy::StaticPriority,
            time_slice_us: 1000,
            vcpu_count: 1,
            vcpu_affinity: alloc::vec![0],
            exclusive_cpus: true,
            memory: Vec::new(),
            passthrough_devices: Vec::new(),
            pci_devices: Vec::new(),
            virtio_devices: Vec::new(),
            extra_irqs: Vec::new(),
            virtual_pl011: true,
            os_images: VmOsImages::default(),
        }
    }
}

/// One VM endpoint participating in an IVSHMEM shared-memory channel.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct IvshmemPeer {
    pub vm_name: String,
    pub bdf: String,
}

/// Inter-VM Shared Memory (IVSHMEM) channel configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct IvshmemChannelConfig {
    pub name: String,
    pub phys_addr: u64,
    pub size: u64,
    pub peers: Vec<IvshmemPeer>,
}

impl IvshmemChannelConfig {
    pub const BAR0_SIZE: u64 = PAGE_SIZE_4K;
    /// Largest power-of-two BAR capacity representable by the vPCI size mask.
    pub const MAX_BAR2_SIZE: u64 = 1 << 31;

    /// Mounted channels must start on the boundary advertised by their PCI BAR2.
    /// Detached storage needs only page alignment. Oversized BARs are rejected separately.
    pub fn bar2_alignment(&self) -> u64 {
        if self.peers.is_empty() {
            PAGE_SIZE_4K
        } else {
            self.size
                .clamp(PAGE_SIZE_4K, Self::MAX_BAR2_SIZE)
                .next_power_of_two()
        }
    }

    /// The PCI size mask reserves a power-of-two guest window. Physical
    /// backing and Stage-2 mappings still cover exactly `size` bytes.
    pub(crate) fn bar2_window_size(&self) -> u64 {
        if self.peers.is_empty() {
            self.size
        } else {
            self.size.max(self.bar2_alignment())
        }
    }

    /// Default doorbell address by mount index when the host has no BAR space.
    pub fn bar0_base(index: usize) -> u64 {
        0xb100_0000u64.saturating_add((index as u64).saturating_mul(Self::BAR0_SIZE))
    }

    /// Virtual doorbell SPI. Only channels attached to this VM count.
    pub fn doorbell_irq(mount_index: usize) -> u32 {
        90u32.saturating_add(mount_index.try_into().unwrap_or(u32::MAX))
    }

    pub(crate) fn has_peer(&self, vm_name: &str) -> bool {
        self.peers.iter().any(|p| p.vm_name == vm_name)
    }

    /// Explicit shared backing is identity-mapped in each participating VM.
    /// Address zero is an unresolved allocation request in the configuration.
    pub(crate) fn peer_ipa_range(&self, vm_name: &str) -> Option<(u64, u64)> {
        if self.phys_addr == 0 || self.size == 0 || !self.has_peer(vm_name) {
            return None;
        }
        let end = self.phys_addr.checked_add(self.bar2_window_size())?;
        Some((self.phys_addr, end))
    }
}

/// Diagnostic severity emitted by the static safety validator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub enum Severity {
    Info,
    Warning,
    Error,
}

/// Single diagnostic finding from static safety validation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct Diagnostic {
    pub code: String,
    pub severity: Severity,
    pub path: String,
    pub message: String,
    pub suggestion: String,
}

/// Result of running [`crate::validate_config`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize, serde::Deserialize))]
pub struct ValidationReport {
    pub valid: bool,
    pub diagnostics: Vec<Diagnostic>,
}

impl ValidationReport {
    /// Returns `true` when zero `Severity::Error` diagnostics were emitted.
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Counts diagnostics matching the given severity.
    pub fn count(&self, severity: Severity) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == severity)
            .count()
    }

    /// Number of error-level diagnostics.
    pub fn error_count(&self) -> usize {
        self.count(Severity::Error)
    }

    /// Number of warning-level diagnostics.
    pub fn warning_count(&self) -> usize {
        self.count(Severity::Warning)
    }
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses a PCI BDF string (`"BB:DD.F"` in hex or `"0xBBBB"` encoded u16) into packed 16-bit BDF.
pub fn parse_bdf(raw: &str) -> Option<u16> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    // Fast path for canonical 7-byte "BB:DD.F" notation (e.g. "00:02.0").
    if bytes.len() == 7 && bytes[2] == b':' && bytes[5] == b'.' {
        let b_hi = hex_nibble(bytes[0])?;
        let b_lo = hex_nibble(bytes[1])?;
        let d_hi = hex_nibble(bytes[3])?;
        let d_lo = hex_nibble(bytes[4])?;
        let func = hex_nibble(bytes[6])?;
        let bus = (b_hi << 4) | b_lo;
        let dev = (d_hi << 4) | d_lo;
        if dev >= 32 || func >= 8 {
            return None;
        }
        return Some(((bus as u16) << 8) | ((dev as u16) << 3) | (func as u16));
    }
    if let Some(hex) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        return u16::from_str_radix(hex, 16).ok();
    }
    let (bus_str, df_str) = s.split_once(':')?;
    let (dev_str, func_str) = df_str.split_once('.')?;
    if bus_str.is_empty()
        || dev_str.is_empty()
        || func_str.is_empty()
        || !bus_str.bytes().all(|b| b.is_ascii_hexdigit())
        || !dev_str.bytes().all(|b| b.is_ascii_hexdigit())
        || !func_str.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let bus = u8::from_str_radix(bus_str, 16).ok()?;
    let dev = u8::from_str_radix(dev_str, 16).ok()?;
    let func = u8::from_str_radix(func_str, 16).ok()?;
    if dev >= 32 || func >= 8 {
        return None;
    }
    Some(((bus as u16) << 8) | ((dev as u16) << 3) | (func as u16))
}

/// Formats a packed 16-bit PCI BDF into canonical `"BB:DD.F"` string.
pub fn format_bdf(bdf: u16) -> String {
    let bus = (bdf >> 8) & 0xff;
    let dev = (bdf >> 3) & 0x1f;
    let func = bdf & 0x7;
    format!("{bus:02x}:{dev:02x}.{func}")
}
