// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Virtual Machine partition (`VmPartition`) lifecycle and [`PartitionManager`].
//!
//! Creates isolated Stage-2 address spaces, binds `VirtualGicV3`, pins static vCPUs,
//! mounts `VdevBus` virtual/mediated devices from `HyperSystemConfig`, and enforces
//! strict per-VM fault containment.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use taichu_arch::mmu::{
    MmuError, Shareability, Stage2Access, Stage2Attr, Stage2MemAttr, Stage2PageTable, Stage2Xn,
    TableLevels,
};
use taichu_arch::vgicv3::VirtualGicV3;
use taichu_arch::{context::TrapFrame, gicv3::gicr};
use taichu_arch::{GuestPhysAddr, IrqId, PhysAddr, VcpuId, VmId};
use taichu_config::{
    HyperSystemConfig, IvshmemChannelConfig, MemAttr, SchedPolicy, SysRegAcl, VmConfig, VmType,
};

use crate::mm::{MemoryError, PhysFrameAllocator};
use crate::sched::{PriorityScheduler, SchedError, VcpuKey};
use crate::vcpu::{FaultReason, Vcpu, VcpuFaultInfo, VcpuState};
use crate::vdev::{
    IvshmemDevice, IvshmemDoorbellEvent, VdevBus, VdevError, VdevSlot, VirtioMmioTrap,
    VirtioQueueKick, Vpci, VpciFunction, Vpl011, Vsyscfg,
};

/// Errors produced during [`VmPartition`] construction or lifecycle transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmError {
    Memory(MemoryError),
    Mmu(MmuError),
    Vdev(VdevError),
    InvalidConfig(&'static str),
    VmNotFound(VmId),
    Scheduler(SchedError),
}

impl From<MemoryError> for VmError {
    fn from(e: MemoryError) -> Self {
        Self::Memory(e)
    }
}

impl From<MmuError> for VmError {
    fn from(e: MmuError) -> Self {
        Self::Mmu(e)
    }
}

impl From<VdevError> for VmError {
    fn from(e: VdevError) -> Self {
        Self::Vdev(e)
    }
}

impl fmt::Display for VmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Memory(e) => write!(f, "VM memory error: {}", e),
            Self::Mmu(e) => write!(f, "VM Stage-2 MMU error: {}", e),
            Self::Vdev(e) => write!(f, "VM vdev error: {}", e),
            Self::InvalidConfig(msg) => write!(f, "invalid VM configuration: {}", msg),
            Self::VmNotFound(id) => write!(f, "VM {} not found", id.0),
            Self::Scheduler(e) => write!(f, "VM scheduler error: {}", e),
        }
    }
}

/// High-level lifecycle state of a [`VmPartition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmLifecycleState {
    Created,
    Running,
    Paused,
    Faulted,
    Shutdown,
}

/// Per-VM fault isolation state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultState {
    Healthy,
    Faulted {
        reason: FaultReason,
        faulting_vcpu: VcpuId,
        info: VcpuFaultInfo,
    },
}

/// Complete isolated Virtual Machine partition managed by EL2.
pub struct VmPartition {
    pub id: VmId,
    pub name: String,
    pub vm_type: VmType,
    pub real_time: bool,
    pub priority: u8,
    pub sched_policy: SchedPolicy,
    pub stage2: Stage2PageTable,
    pub vgic: VirtualGicV3,
    pub vgic_gicd_base: GuestPhysAddr,
    pub vgic_gicd_size: u64,
    pub vgic_gicr_base: GuestPhysAddr,
    pub vgic_gicr_size: u64,
    pub vcpus: Vec<Vcpu>,
    pub vdev_bus: VdevBus,
    pub passthrough_irqs: Vec<IrqId>,
    pub lifecycle: VmLifecycleState,
    pub fault_state: FaultState,
}

impl VmPartition {
    // VMID zero is reserved for the hypervisor Stage-2-off context.
    fn runtime_id(config_id: u16) -> Result<VmId, VmError> {
        config_id
            .checked_add(1)
            .map(VmId::new)
            .ok_or(VmError::InvalidConfig(
                "VM id u16::MAX overflows 1-based VMID",
            ))
    }

    /// Builds the CPU mappings and virtual devices of a [`VmPartition`].
    /// The caller must first validate the config and authorize physical resources
    /// for the platform. This routine does not configure DMA isolation.
    pub fn create_from_config(
        vm_cfg: &VmConfig,
        sys_cfg: &HyperSystemConfig,
        alloc: &mut PhysFrameAllocator,
        boot_cntpct: u64,
    ) -> Result<Self, VmError> {
        let vmid = Self::runtime_id(vm_cfg.id)?;

        // Collect device IRQs and ACLs before allocating translation tables.
        let mut passthrough_irqs = Vec::new();
        let mut acl_rules: Vec<SysRegAcl> = sys_cfg.default_sys_reg_acl.clone();
        for pdev in &vm_cfg.passthrough_devices {
            for &irq in &pdev.irqs {
                passthrough_irqs.push(IrqId::new(irq));
            }
            // Vsyscfg keeps the last rule per address. Device overrides must
            // follow every platform default, including repeated addresses.
            acl_rules.extend_from_slice(&pdev.sys_reg_acls);
        }
        for &irq in &vm_cfg.extra_irqs {
            passthrough_irqs.push(IrqId::new(irq));
        }

        // Collect IVSHMEM endpoints for the virtual device bus.
        let mut ivshm_mounts: Vec<(&str, u16, u16, u64, u64, u16)> = Vec::new();
        for chan in &sys_cfg.ivshmem_channels {
            if let Some(peer_pos) = chan.peers.iter().position(|p| p.vm_name == vm_cfg.name) {
                if chan.phys_addr == 0 {
                    return Err(VmError::InvalidConfig(
                        "IVSHMEM backing has not been assigned",
                    ));
                }
                if chan.size > IvshmemChannelConfig::MAX_BAR2_SIZE {
                    return Err(VmError::InvalidConfig(
                        "IVSHMEM exceeds the 2 GiB BAR2 limit",
                    ));
                }
                if chan.phys_addr & (chan.bar2_alignment() - 1) != 0 {
                    return Err(VmError::InvalidConfig(
                        "IVSHMEM backing is misaligned for BAR2",
                    ));
                }
                let bdf = taichu_config::parse_bdf(&chan.peers[peer_pos].bdf)
                    .ok_or(VmError::InvalidConfig("invalid IVSHMEM peer BDF"))?;
                if !sys_cfg.platform.ecam_contains_bdf(bdf) {
                    return Err(VmError::InvalidConfig("IVSHMEM BDF exceeds virtual ECAM"));
                }
                ivshm_mounts.push((
                    chan.name.as_str(),
                    peer_pos as u16,
                    chan.peers.len() as u16,
                    chan.phys_addr,
                    chan.size,
                    bdf,
                ));
            }
        }

        // Bind VirtualGicV3 and map timer + passthrough IRQs.
        let vcpu_count = vm_cfg.vcpu_count.max(1) as usize;
        let max_irqs = (sys_cfg.platform.gic.max_spi_irq as usize)
            .saturating_add(1)
            .clamp(64, taichu_arch::vgicv3::MAX_VGIC_IRQS);
        let mut vgic = VirtualGicV3::new(vcpu_count, max_irqs);
        // Board descriptions may contain more SPIs than this kernel build supports.
        let device_irq = |intid: u32| {
            if intid as usize >= max_irqs {
                return Err(VmError::InvalidConfig(
                    "device INTID exceeds virtual GIC range",
                ));
            }
            Ok(IrqId::new(intid))
        };
        for &hirq in &passthrough_irqs {
            if !vgic.map_hw_irq(VcpuId::BSP, hirq, hirq) {
                return Err(VmError::InvalidConfig(
                    "passthrough INTID exceeds virtual GIC range",
                ));
            }
        }

        // Build VdevBus (Vpl011, Vsyscfg, Vpci, IvshmemDevice, VirtioMmioTrap).
        let mut vdev_bus = VdevBus::new();
        if vm_cfg.virtual_pl011 {
            let uart_base = GuestPhysAddr::new(sys_cfg.platform.uart.base_addr);
            let uart_irq = device_irq(sys_cfg.platform.uart.irq)?;
            vdev_bus.register(VdevSlot::Pl011(Vpl011::new(uart_base, uart_irq)))?;
        }
        if !acl_rules.is_empty() {
            let syscfg = Vsyscfg::from_rules(acl_rules)
                .ok_or(VmError::InvalidConfig("Vsyscfg window overflows u64"))?;
            vdev_bus.register(VdevSlot::Syscfg(syscfg))?;
        }
        if !ivshm_mounts.is_empty() || !vm_cfg.pci_devices.is_empty() {
            let (ecam_base, ecam_size) = sys_cfg.platform.virtual_ecam();
            let (bar0_base, _) = sys_cfg.platform.ivshmem_bar0_window(ivshm_mounts.len());
            let mut vpci = Vpci::new(GuestPhysAddr::new(ecam_base), ecam_size);
            for (idx, (cname, peer_id, max_peers, shmem_pa, shmem_sz, bdf)) in
                ivshm_mounts.into_iter().enumerate()
            {
                let bar0 = bar0_base + (idx as u64) * IvshmemChannelConfig::BAR0_SIZE;
                let irq = device_irq(IvshmemChannelConfig::doorbell_irq(idx))?;
                vpci.add_function(VpciFunction::ivshmem(bdf, bar0, shmem_pa, shmem_sz as u32));
                vdev_bus.register(VdevSlot::Ivshmem(IvshmemDevice::new(
                    cname,
                    vmid,
                    GuestPhysAddr::new(bar0),
                    peer_id,
                    max_peers,
                    irq,
                )))?;
            }
            vdev_bus.register(VdevSlot::PciEcam(vpci))?;
        }

        for (idx, vdev) in vm_cfg.virtio_devices.iter().enumerate() {
            let mmio_base = vdev.effective_mmio_base(idx);
            let irq = device_irq(vdev.effective_irq(idx))?;
            vdev_bus.register(VdevSlot::VirtioTrap(VirtioMmioTrap::new(
                vdev.name.clone(),
                vmid,
                GuestPhysAddr::new(mmio_base),
                irq,
                vdev.kind,
            )))?;
        }

        // Traps have no Stage-2 leaves but their IPAs must still fit the walk.
        // Region ends are exclusive, so a window ending at 2^39 fits an L1 root.
        let ipa_end = Self::max_ipa_end(vm_cfg, sys_cfg).max(vdev_bus.end_ipa());
        let levels = if ipa_end > (1u64 << TableLevels::Level4_48Bit.address_bits()) {
            return Err(MmuError::AddressOverflow.into());
        } else if ipa_end > (1u64 << TableLevels::Level3_39Bit.address_bits()) {
            TableLevels::Level4_48Bit
        } else {
            TableLevels::Level3_39Bit
        };

        // Initialize static pCPU-pinned vCPUs (reserve priority 255 for IDLE).
        let priority = vm_cfg.priority.min(crate::sched::MAX_GUEST_PRIORITY as u32) as u8;
        let tick_ms = (vm_cfg.time_slice_us / 1000).max(1);
        let mut vcpus = Vec::with_capacity(vcpu_count);
        for i in 0..vcpu_count {
            let pcpu_id = vm_cfg
                .vcpu_affinity
                .get(i)
                .copied()
                .unwrap_or((i as u32) % sys_cfg.platform.cpu_count.max(1));
            let mut vcpu = Vcpu::new(
                vmid,
                VcpuId::new(i as u16),
                pcpu_id,
                priority,
                vm_cfg.sched_policy,
                tick_ms,
                boot_cntpct,
            );
            if i == 0 {
                let entry_ipa = GuestPhysAddr::new(vm_cfg.os_images.kernel_entry_ipa);
                let dtb_ipa = vm_cfg.os_images.dtb_entry_ipa;
                vcpu.configure_entry(entry_ipa, dtb_ipa);
            }
            vcpus.push(vcpu);
        }

        let mut stage2 = Stage2PageTable::try_new(vmid, levels, alloc)?;
        let mapped = (|| {
            for region in vm_cfg.memory.iter().chain(
                vm_cfg
                    .passthrough_devices
                    .iter()
                    .flat_map(|dev| &dev.mmio_regions),
            ) {
                stage2.map_region(
                    GuestPhysAddr::new(region.guest_ipa),
                    PhysAddr::new(region.host_pa),
                    region.size,
                    Self::stage2_attr_for_region(region.attr, region.read_only),
                    alloc,
                )?;
            }
            for channel in &sys_cfg.ivshmem_channels {
                if channel.peers.iter().any(|peer| peer.vm_name == vm_cfg.name) {
                    stage2.map_region(
                        GuestPhysAddr::new(channel.phys_addr),
                        PhysAddr::new(channel.phys_addr),
                        channel.size,
                        Stage2Attr::GUEST_SHARED_RW,
                        alloc,
                    )?;
                }
            }
            Ok::<(), MmuError>(())
        })();
        if let Err(error) = mapped {
            // SAFETY: The incomplete table was never installed.
            unsafe { stage2.release(alloc) };
            return Err(error.into());
        }

        Ok(Self {
            id: vmid,
            name: vm_cfg.name.clone(),
            vm_type: vm_cfg.vm_type,
            real_time: vm_cfg.real_time,
            priority,
            sched_policy: vm_cfg.sched_policy,
            stage2,
            vgic,
            vgic_gicd_base: GuestPhysAddr::new(sys_cfg.platform.gic.gicd_base),
            vgic_gicd_size: sys_cfg.platform.gic.gicd_size,
            vgic_gicr_base: GuestPhysAddr::new(sys_cfg.platform.gic.gicr_base),
            vgic_gicr_size: sys_cfg.platform.gic.gicr_size,
            vcpus,
            vdev_bus,
            passthrough_irqs,
            lifecycle: VmLifecycleState::Created,
            fault_state: FaultState::Healthy,
        })
    }

    /// Registers all vCPUs of this VM into `sched` with static physical CPU pinning.
    pub fn register_with_scheduler(
        &self,
        sched: &mut PriorityScheduler,
    ) -> Result<(), crate::sched::SchedError> {
        for vcpu in &self.vcpus {
            if vcpu.pcpu_id as usize >= sched.num_pcpus() {
                return Err(SchedError::InvalidPcpu(vcpu.pcpu_id));
            }
            let key = VcpuKey::new(self.id, vcpu.id);
            if sched.vcpu_state(key).is_some() {
                return Err(SchedError::DuplicateVcpu(key));
            }
        }
        for vcpu in &self.vcpus {
            sched.register_vcpu(
                self.id,
                vcpu.id,
                vcpu.pcpu_id,
                vcpu.priority,
                vcpu.policy,
                vcpu.time_slice_ticks,
                vcpu.state,
            )?;
        }
        Ok(())
    }

    /// Marks this VM and its faulting vCPU as [`VmLifecycleState::Faulted`], containing the
    /// fault to this VM alone without affecting EL2 or sibling partitions.
    pub fn contain_fault(&mut self, vcpu_idx: usize, reason: FaultReason, frame: &TrapFrame) {
        let faulting_vcpu = VcpuId::new(vcpu_idx as u16);
        if let Some(vcpu) = self.vcpus.get_mut(vcpu_idx) {
            vcpu.mark_faulted(reason, frame);
            let info = vcpu.fault_info.expect("mark_faulted populates fault_info");
            self.fault_state = FaultState::Faulted {
                reason,
                faulting_vcpu,
                info,
            };
        }
        for (i, vcpu) in self.vcpus.iter_mut().enumerate() {
            if i != vcpu_idx && vcpu.state != VcpuState::Halted {
                vcpu.state = VcpuState::Faulted;
            }
        }
        self.lifecycle = VmLifecycleState::Faulted;
    }

    /// Transitions this VM cleanly to [`VmLifecycleState::Shutdown`].
    pub fn shutdown(&mut self) {
        for vcpu in &mut self.vcpus {
            vcpu.state = VcpuState::Halted;
        }
        self.lifecycle = VmLifecycleState::Shutdown;
    }

    /// Reflect this partition's PL011 level in the virtual GIC. A partition
    /// without a UART owns no such SPI, and IRQ zero means polling only.
    pub fn sync_uart_irq(&mut self) -> Option<VcpuId> {
        let uart = self.vdev_bus.pl011()?;
        let irq = uart.irq();
        if !irq.is_spi() {
            return None;
        }
        if uart.is_irq_asserted() {
            self.vgic.inject_irq(VcpuId::BSP, irq, None);
            Some(self.vgic.spi_target(irq))
        } else {
            self.vgic.deassert_spi(irq);
            None
        }
    }

    /// Handles a guest Data Abort targeting virtual `GICD` or `GICR` MMIO if `ipa` matches
    /// without straddling the region end.
    pub fn try_vgic_read(&self, vcpu_id: VcpuId, ipa: GuestPhysAddr, size: u8) -> Option<u64> {
        let addr = ipa.as_u64();
        let access_end = addr.checked_add(size as u64)?;
        let gicd_start = self.vgic_gicd_base.as_u64();
        let gicd_end = gicd_start.saturating_add(self.vgic_gicd_size);
        if addr >= gicd_start && access_end <= gicd_end {
            return Some(
                self.vgic
                    .emulate_gicd_read((addr - gicd_start) as usize, size),
            );
        }

        let gicr_start = self.vgic_gicr_base.as_u64();
        let gicr_end = gicr_start.saturating_add(self.vgic_gicr_size);
        if addr >= gicr_start && access_end <= gicr_end {
            // Each GICR frame is 128 KiB (2 * 64 KiB: RD_base + SGI_base).
            let rel = (addr - gicr_start) as usize;
            let target_vcpu = VcpuId::new((rel / gicr::STRIDE_V3) as u16);
            let reg_off = rel % gicr::STRIDE_V3;
            let _ = vcpu_id;
            return Some(
                self.vgic
                    .emulate_gicr_read_sized(target_vcpu, reg_off, size),
            );
        }
        None
    }

    /// Handles a guest MMIO write targeting virtual `GICD` or `GICR` if `ipa` matches
    /// without straddling the region end.
    pub fn try_vgic_write(&mut self, ipa: GuestPhysAddr, size: u8, val: u64) -> bool {
        self.try_vgic_write_with_targets(ipa, size, val, |_| {})
    }

    pub(crate) fn try_vgic_write_with_targets(
        &mut self,
        ipa: GuestPhysAddr,
        size: u8,
        val: u64,
        mut on_target: impl FnMut(&Vcpu),
    ) -> bool {
        let addr = ipa.as_u64();
        let Some(access_end) = addr.checked_add(size as u64) else {
            return false;
        };
        let gicd_start = self.vgic_gicd_base.as_u64();
        let gicd_end = gicd_start.saturating_add(self.vgic_gicd_size);
        if addr >= gicd_start && access_end <= gicd_end {
            self.vgic.emulate_gicd_write_with_targets(
                (addr - gicd_start) as usize,
                size,
                val,
                |i| {
                    if let Some(vcpu) = self.vcpus.get(i) {
                        on_target(vcpu);
                    }
                },
            );
            return true;
        }

        let gicr_start = self.vgic_gicr_base.as_u64();
        let gicr_end = gicr_start.saturating_add(self.vgic_gicr_size);
        if addr >= gicr_start && access_end <= gicr_end {
            let rel = (addr - gicr_start) as usize;
            let target_vcpu = VcpuId::new((rel / gicr::STRIDE_V3) as u16);
            let reg_off = rel % gicr::STRIDE_V3;
            if self
                .vgic
                .emulate_gicr_write_and_notify(target_vcpu, reg_off, size, val)
            {
                if let Some(vcpu) = self.vcpus.get(target_vcpu.as_usize()) {
                    on_target(vcpu);
                }
            }
            return true;
        }
        false
    }

    fn max_ipa_end(vm_cfg: &VmConfig, sys_cfg: &HyperSystemConfig) -> u64 {
        let mut max_end = 0u64;
        let gic = &sys_cfg.platform.gic;
        for (base, len) in [
            (gic.gicd_base, gic.gicd_size),
            (gic.gicr_base, gic.gicr_size),
        ] {
            if len != 0 {
                max_end = max_end.max(base.saturating_add(len));
            }
        }
        for m in &vm_cfg.memory {
            max_end = max_end.max(m.guest_end().unwrap_or(u64::MAX));
        }
        for p in &vm_cfg.passthrough_devices {
            for m in &p.mmio_regions {
                max_end = max_end.max(m.guest_end().unwrap_or(u64::MAX));
            }
        }
        for c in &sys_cfg.ivshmem_channels {
            if c.peers.iter().any(|peer| peer.vm_name == vm_cfg.name) {
                max_end = max_end.max(c.phys_addr.saturating_add(c.size));
            }
        }
        max_end
    }

    const fn stage2_attr_for_region(attr: MemAttr, read_only: bool) -> Stage2Attr {
        match attr {
            MemAttr::NormalWriteBack => {
                if read_only {
                    Stage2Attr::GUEST_RAM_RO
                } else {
                    Stage2Attr::GUEST_RAM_RWX
                }
            }
            MemAttr::NormalNonCacheable => Stage2Attr {
                s2ap: if read_only {
                    Stage2Access::ReadOnly
                } else {
                    Stage2Access::ReadWrite
                },
                mem_attr: Stage2MemAttr::NormalNc,
                af: true,
                sh: Shareability::InnerShareable,
                xn: Stage2Xn::NoExecute,
            },
            MemAttr::Device if read_only => Stage2Attr {
                s2ap: Stage2Access::ReadOnly,
                ..Stage2Attr::GUEST_DEVICE_RW
            },
            MemAttr::Device => Stage2Attr::GUEST_DEVICE_RW,
        }
    }
}

/// Multi-VM partition coordinator owning all active [`VmPartition`] instances.
#[derive(Default)]
pub struct PartitionManager {
    pub partitions: Vec<VmPartition>,
}

impl PartitionManager {
    /// Creates an empty [`PartitionManager`].
    pub const fn new() -> Self {
        Self {
            partitions: Vec::new(),
        }
    }

    /// Instantiates all VMs defined in `sys_cfg` and registers their vCPUs in `sched`.
    pub fn create_all_from_config(
        sys_cfg: &HyperSystemConfig,
        alloc: &mut PhysFrameAllocator,
        sched: &mut PriorityScheduler,
        boot_cntpct: u64,
    ) -> Result<Self, VmError> {
        let mut mgr = Self::new();
        for vm_cfg in &sys_cfg.vms {
            if let Err(error) = mgr.add_from_config(vm_cfg, sys_cfg, alloc, sched, boot_cntpct) {
                for vm in mgr.partitions.drain(..) {
                    sched.unregister_vm(vm.id);
                    // SAFETY: None of the VMs built by this call have been entered.
                    unsafe { vm.stage2.release(alloc) };
                }
                return Err(error);
            }
        }
        Ok(mgr)
    }

    /// Adds a validated partition and registers its vCPUs as a single operation.
    pub fn add_from_config(
        &mut self,
        vm_cfg: &VmConfig,
        sys_cfg: &HyperSystemConfig,
        alloc: &mut PhysFrameAllocator,
        sched: &mut PriorityScheduler,
        boot_cntpct: u64,
    ) -> Result<VmId, VmError> {
        let id = VmPartition::runtime_id(vm_cfg.id)?;
        if sched.owns_vm(id)
            || self
                .partitions
                .iter()
                .any(|vm| vm.id == id || vm.name == vm_cfg.name)
        {
            return Err(VmError::InvalidConfig("VM id or name already in use"));
        }
        let vm = VmPartition::create_from_config(vm_cfg, sys_cfg, alloc, boot_cntpct)?;
        if let Err(error) = vm.register_with_scheduler(sched) {
            // SAFETY: The VM has not been entered and cannot be scheduled.
            unsafe { vm.stage2.release(alloc) };
            return Err(VmError::Scheduler(error));
        }
        self.partitions.push(vm);
        Ok(id)
    }

    /// Removes the partition, its scheduler entries and its Stage-2 table frames.
    ///
    /// # Safety
    /// The caller must stop all of the VM's vCPUs, device access and DMA, invalidate its
    /// cached translations, and prevent any CPU from re-entering the guest.
    pub unsafe fn remove_quiesced(
        &mut self,
        vm_id: VmId,
        alloc: &mut PhysFrameAllocator,
        sched: &mut PriorityScheduler,
    ) -> Result<(), VmError> {
        let index = self
            .partitions
            .iter()
            .position(|vm| vm.id == vm_id)
            .ok_or(VmError::VmNotFound(vm_id))?;
        sched.unregister_vm(vm_id);
        let vm = self.partitions.remove(index);
        // SAFETY: The caller guarantees that the translation tables are no longer in use.
        unsafe { vm.stage2.release(alloc) };
        Ok(())
    }

    /// Looks up a partition immutably by [`VmId`].
    pub fn get(&self, vm_id: VmId) -> Option<&VmPartition> {
        self.partitions.iter().find(|v| v.id == vm_id)
    }

    /// Looks up a partition mutably by [`VmId`].
    pub fn get_mut(&mut self, vm_id: VmId) -> Option<&mut VmPartition> {
        self.partitions.iter_mut().find(|v| v.id == vm_id)
    }

    /// Routes all pending IVSHMEM doorbells between peer VMs and injects virtual IRQs into
    /// target peer `VirtualGicV3` instances. Returns the number of doorbells delivered.
    pub fn route_ivshmem_doorbells(&mut self) -> usize {
        self.route_ivshmem_doorbells_with_kick(|_| {})
    }

    /// As above, also reporting runnable physical targets for an EL2 wakeup.
    /// The caller sends the kicks after publishing the interrupt state.
    pub fn route_ivshmem_doorbells_with_kick(&mut self, mut kick: impl FnMut(u32)) -> usize {
        let mut outbound: Vec<IvshmemDoorbellEvent> = Vec::new();
        for vm in &mut self.partitions {
            for ivshm in vm.vdev_bus.ivshmem_devices_mut() {
                outbound.extend(ivshm.take_pending_doorbells());
            }
        }
        let mut delivered = 0usize;
        for vm in &mut self.partitions {
            if matches!(
                vm.lifecycle,
                VmLifecycleState::Shutdown | VmLifecycleState::Faulted
            ) {
                continue;
            }
            for ivshm in vm.vdev_bus.ivshmem_devices_mut() {
                let mut count = ivshm.take_unmasked_vectors().count_ones() as usize;
                for ev in &outbound {
                    if ivshm.peer_id() == ev.target_peer
                        && ivshm.channel_name() == ev.channel_name
                        && ivshm.receive_doorbell(ev.vector_id)
                    {
                        count += 1;
                    }
                }
                let irq = ivshm.irq();
                if count != 0 && vm.vgic.inject_irq(VcpuId::BSP, irq, None) {
                    delivered += count;
                    if !vm.vgic.spi_delivery_enabled(irq) {
                        continue;
                    }
                    let target = vm.vgic.spi_target(irq);
                    if let Some(vcpu) = vm.vcpus.get(target.as_usize()).filter(|v| v.is_runnable())
                    {
                        kick(vcpu.pcpu_id);
                    }
                }
            }
        }
        delivered
    }

    /// Collects pending VirtIO split-queue notifications across all guest VMs for Dom0 `taichu-dm`.
    pub fn drain_virtio_kicks(&mut self) -> Vec<VirtioQueueKick> {
        let mut kicks = Vec::new();
        for vm in &mut self.partitions {
            for trap in vm.vdev_bus.virtio_traps_mut() {
                kicks.extend(trap.take_kicks());
            }
        }
        kicks
    }

    /// Applies a [`SchedDecision`] transition record (`VcpuKey`) if needed.
    pub fn mark_running(&mut self, key: VcpuKey) {
        if let Some(vm) = self.get_mut(key.vm_id) {
            if vm.lifecycle == VmLifecycleState::Created {
                vm.lifecycle = VmLifecycleState::Running;
            }
            if let Some(vcpu) = vm.vcpus.get_mut(key.vcpu_id.as_usize()) {
                vcpu.state = VcpuState::Running;
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
