// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Virtual GICv3 (`VirtualGicV3`) state machine and List Register scheduler.
//!
//! Hardware-independent and fully unit-tested on `x86_64` hosts:
//! - Per-vCPU private interrupt state (SGIs `0..16`, PPIs `16..32`)
//! - Shared VM SPI state (`32..MAX_VGIC_IRQS`) with target vCPU affinity routing
//! - Pending / Active / Enabled / Group1 bitmaps and priority/trigger-mode state
//! - Hardware passthrough IRQ linkage (`hw_irq: Option<IrqId>`)
//! - List Register allocation (`ICH_LR<n>_EL2`), maintenance IRQ refill (`ICH_EISR_EL2`),
//!   and virtual `GICD` / `GICR` MMIO emulation.

mod resident;

use resident::LrChange;

use alloc::vec;
use alloc::vec::Vec;
use core::mem::MaybeUninit;

use crate::gicv3::{gicd, gicr, ich_hcr_el2, ListRegister, LrState, Sgi1rValue, TriggerMode};
use crate::types::{IrqId, VcpuId};

/// Maximum virtual INTIDs supported per VM. RK3588 uses platform SPIs above 255.
pub const MAX_VGIC_IRQS: usize = if cfg!(feature = "rk3588") { 512 } else { 256 };
const WORDS_ALL: usize = MAX_VGIC_IRQS / 32;
const NUM_PRIVATE_IRQS: usize = 32;

/// Abstraction over hardware/mock `ICH_*` List Registers so `VirtualGicV3` sync logic
/// runs identically on bare-metal EL2 and host unit tests.
pub trait GicV3HwLrs {
    /// Returns the number of available List Registers (`<= 16`).
    fn num_lrs(&self) -> usize;
    /// Reads `ICH_HCR_EL2`.
    fn read_hcr(&self) -> u64;
    /// Writes `ICH_HCR_EL2`.
    fn write_hcr(&mut self, val: u64);
    /// Reads `ICH_EISR_EL2` (EOI maintenance status bitmap).
    fn read_eisr(&self) -> u64;
    /// Reads `ICH_ELRSR_EL2` (empty LR bitmap).
    fn read_elrsr(&self) -> u64;
    /// Reads `ICH_LR<idx>_EL2`.
    fn read_lr(&self, idx: usize) -> ListRegister;
    /// Writes `ICH_LR<idx>_EL2`.
    fn write_lr(&mut self, idx: usize, lr: ListRegister);
    /// Release an acknowledged physical IRQ when EL2 takes over its deactivation.
    fn deactivate(&mut self, _irq: IrqId) {}
}

/// Production [`GicV3HwLrs`] backed by real AArch64 `ICH_*_EL2` system registers.
#[derive(Debug, Default, Clone, Copy)]
pub struct HardwareGicV3Lrs {
    reserved_last: bool,
}

impl HardwareGicV3Lrs {
    /// Keeps the last hardware LR out of the virtual distributor's allocation.
    pub const fn new(reserved_last: bool) -> Self {
        Self { reserved_last }
    }
}

impl GicV3HwLrs for HardwareGicV3Lrs {
    #[inline]
    fn num_lrs(&self) -> usize {
        crate::gicv3::num_list_registers().saturating_sub(self.reserved_last as usize)
    }

    #[inline]
    fn read_hcr(&self) -> u64 {
        crate::gicv3::read_ich_hcr_el2()
    }

    #[inline]
    fn write_hcr(&mut self, val: u64) {
        // SAFETY: Caller executes at EL2 with GICv3 virtualization active.
        unsafe { crate::gicv3::write_ich_hcr_el2(val) }
    }

    #[inline]
    fn read_eisr(&self) -> u64 {
        crate::gicv3::read_ich_eisr_el2()
    }

    #[inline]
    fn read_elrsr(&self) -> u64 {
        crate::gicv3::read_ich_elrsr_el2()
    }

    #[inline]
    fn read_lr(&self, idx: usize) -> ListRegister {
        ListRegister::decode(crate::gicv3::read_ich_lr(idx))
    }

    fn deactivate(&mut self, irq: IrqId) {
        // SAFETY: The caller owns this physical acknowledgement and has retired its LR.
        unsafe { crate::gicv3::write_icc_dir_el1(irq) };
    }

    #[inline]
    fn write_lr(&mut self, idx: usize, lr: ListRegister) {
        // SAFETY: `idx` is bounded by `num_lrs()` and called at EL2.
        unsafe { crate::gicv3::write_ich_lr(idx, lr.encode()) }
    }
}

/// Per-vCPU private interrupt state (SGIs `0..16` and PPIs `16..32`) and LR residency tracking.
#[derive(Debug, Clone)]
pub struct VgicVcpuState {
    /// Enabled bitmap for INTIDs `0..32`.
    pub enabled: u32,
    /// Pending bitmap for INTIDs `0..32`.
    pub pending: u32,
    /// Active bitmap for INTIDs `0..32`.
    pub active: u32,
    /// Group 1 bitmap for INTIDs `0..32` (defaults to all Group 1).
    pub group1: u32,
    /// Trigger mode bitmap for PPIs (`1` = edge, `0` = level).
    pub edge_triggered: u32,
    /// Interrupt priorities for INTIDs `0..32`.
    pub priority: [u8; NUM_PRIVATE_IRQS],
    /// Optional physical INTID mapped to each private virtual INTID (e.g., virtual/phys timer PPI).
    pub hw_irq: [Option<IrqId>; NUM_PRIVATE_IRQS],
    /// Saved `ICH_HCR_EL2` across vCPU context switches.
    pub ich_hcr: u64,
    /// Saved `ICH_VMCR_EL2` across vCPU context switches.
    pub ich_vmcr: u64,
    /// LRs installed on the owner, refreshed on exit before MMIO emulation.
    pub saved_lrs: [ListRegister; 16],
    /// Slots currently owned by the vGIC.
    pub live_lrs: u16,
    /// A distributor/redistributor write requires re-evaluation on the owner.
    pub dirty_lrs: u16,
    /// Subset of dirty slots whose pending occurrence has been cleared.
    pub cancel_lrs: u16,
    /// Slots whose active occurrence was cleared by the guest distributor.
    pub deactivate_lrs: u16,
    /// Physical IRQs awaiting software EOI maintenance after a hardware LR was re-pended.
    pub deferred_dir: [Option<IrqId>; 16],
    /// Physical acknowledgements held by this CPU while waiting for an LR.
    pub queued_hw: [u32; WORDS_ALL],
    /// Canceled physical acknowledgements to release on this CPU.
    pub release_hw: [u32; WORDS_ALL],
    /// Nonempty words in `release_hw`.
    pub release_words: u32,
}

impl Default for VgicVcpuState {
    fn default() -> Self {
        Self::new()
    }
}

impl VgicVcpuState {
    /// Creates default per-vCPU vGIC state with SGIs enabled (`0..16`).
    pub const fn new() -> Self {
        Self {
            enabled: 0x0000_FFFF, // SGIs 0..15 enabled by default per GICv3 spec
            pending: 0,
            active: 0,
            group1: u32::MAX,
            edge_triggered: 0x0000_FFFF, // SGIs are edge-triggered
            priority: [0xA0; NUM_PRIVATE_IRQS],
            hw_irq: [None; NUM_PRIVATE_IRQS],
            ich_hcr: ich_hcr_el2::EN,
            ich_vmcr: 0,
            saved_lrs: [ListRegister::EMPTY; 16],
            live_lrs: 0,
            dirty_lrs: 0,
            cancel_lrs: 0,
            deactivate_lrs: 0,
            deferred_dir: [None; 16],
            queued_hw: [0; WORDS_ALL],
            release_hw: [0; WORDS_ALL],
            release_words: 0,
        }
    }
}

/// Virtual GICv3 (`VirtualGicV3`) state machine for a single guest VM.
#[derive(Debug, Clone)]
pub struct VirtualGicV3 {
    /// Guest `GICD_CTLR` enable bits (hot cache line).
    gicd_ctlr: u32,
    /// Bitmask of words with a pending, enabled SPI available for a new LR.
    spi_pending_summary: u32,
    /// Per-vCPU private-IRQ ready summary for vCPU `0..64`: bit `i` is `1` iff
    /// an enabled, non-active private IRQ is pending. Enables L1-hot idle `sync_to_lrs`.
    priv_ready_mask: u64,
    /// vCPUs with pending withdrawals. Idle entry skips the heap LR shadows.
    refresh_mask: u64,
    /// Total number of virtual INTIDs (`<= MAX_VGIC_IRQS`, multiple of 32).
    num_irqs: usize,
    /// Per-vCPU private interrupt state.
    vcpus: Vec<VgicVcpuState>,
    /// Shared SPI enabled bitmap (`WORDS_ALL` x 32; indices `< 32` unused here).
    spi_enabled: [u32; WORDS_ALL],
    /// Shared SPI pending bitmap.
    spi_pending: [u32; WORDS_ALL],
    /// ISPENDR latches survive a peripheral's level deassertion. Distinguish
    /// a queued occurrence from one already assigned to a hardware slot.
    latched_spis: [u32; WORDS_ALL],
    listed_latches: [u32; WORDS_ALL],
    /// An SPI occupies at most one LR across all vCPUs, even while rerouting.
    listed_spis: [u32; WORDS_ALL],
    /// Shared interrupts with a physical mapping. Keeps software-only
    /// level deassertions off the per-vCPU slow path.
    mapped_spis: [u32; WORDS_ALL],
    /// Owners to wake after LR withdrawal or a level deassertion.
    deferred_kicks: u64,
    /// Shared SPI active bitmap.
    spi_active: [u32; WORDS_ALL],
    /// Shared SPI Group 1 bitmap.
    spi_group1: [u32; WORDS_ALL],
    /// Shared SPI trigger mode (`1` = edge, `0` = level).
    spi_edge: [u32; WORDS_ALL],
    /// Priority per INTID (`32..MAX_VGIC_IRQS`).
    spi_priority: [u8; MAX_VGIC_IRQS],
    /// Target vCPU index per INTID (`32..MAX_VGIC_IRQS`).
    spi_target: [VcpuId; MAX_VGIC_IRQS],
    /// Raw 64-bit `GICD_IROUTER<n>` values exposed back on guest read.
    spi_irouter: [u64; MAX_VGIC_IRQS],
    /// Optional physical INTID for passthrough SPIs (`32..MAX_VGIC_IRQS`).
    spi_hw_irq: [Option<IrqId>; MAX_VGIC_IRQS],
}

impl VirtualGicV3 {
    /// Creates a new `VirtualGicV3` instance for `num_vcpus` with `num_irqs` lines
    /// (clamped to `[32, MAX_VGIC_IRQS]` and rounded up to a multiple of 32).
    pub fn new(num_vcpus: usize, num_irqs: usize) -> Self {
        let clamped_irqs = num_irqs.clamp(32, MAX_VGIC_IRQS);
        let aligned_irqs = (clamped_irqs + 31) & !31;
        Self {
            gicd_ctlr: gicd::CTLR_ARE_NS,
            spi_pending_summary: 0,
            priv_ready_mask: 0,
            refresh_mask: 0,
            num_irqs: aligned_irqs,
            vcpus: vec![VgicVcpuState::new(); num_vcpus.max(1)],
            spi_enabled: [0; WORDS_ALL],
            spi_pending: [0; WORDS_ALL],
            latched_spis: [0; WORDS_ALL],
            listed_latches: [0; WORDS_ALL],
            listed_spis: [0; WORDS_ALL],
            mapped_spis: [0; WORDS_ALL],
            deferred_kicks: 0,
            spi_active: [0; WORDS_ALL],
            spi_group1: [u32::MAX; WORDS_ALL],
            spi_edge: [0; WORDS_ALL],
            spi_priority: [0xA0; MAX_VGIC_IRQS],
            spi_target: [VcpuId::BSP; MAX_VGIC_IRQS],
            spi_irouter: [0; MAX_VGIC_IRQS],
            spi_hw_irq: [None; MAX_VGIC_IRQS],
        }
    }

    #[inline(always)]
    fn ready_spis(&self, word: usize) -> u32 {
        self.spi_pending[word]
            & self.spi_enabled[word]
            & !self.listed_spis[word]
            & !self.spi_active[word]
    }

    #[inline(always)]
    fn update_spi_summary(&mut self, word: usize) {
        debug_assert!(word < WORDS_ALL);
        let has = (self.ready_spis(word) != 0) as u32;
        let bit = 1u32 << word;
        self.spi_pending_summary = (self.spi_pending_summary & !bit) | (has << word);
    }

    #[inline(always)]
    fn update_priv_summary(&mut self, vcpu_idx: usize) {
        if vcpu_idx < 64 {
            let s = &self.vcpus[vcpu_idx];
            let has = (s.ready_private() != 0) as u64;
            let bit = 1u64 << vcpu_idx;
            self.priv_ready_mask = (self.priv_ready_mask & !bit) | (has << vcpu_idx);
        }
    }

    /// Returns the number of configured virtual IRQs.
    #[inline]
    pub const fn num_irqs(&self) -> usize {
        self.num_irqs
    }

    /// Returns the number of vCPUs managed by this vGIC.
    #[inline]
    pub fn num_vcpus(&self) -> usize {
        self.vcpus.len()
    }

    /// Returns the target vCPU currently routed for shared SPI `virq` (`>= 32`).
    #[inline]
    pub fn spi_target(&self, virq: IrqId) -> VcpuId {
        let id = virq.as_usize();
        if id >= NUM_PRIVATE_IRQS && id < self.num_irqs {
            self.spi_target[id]
        } else {
            VcpuId::BSP
        }
    }

    /// Binds a physical passthrough IRQ (`hw_irq`) to a virtual IRQ (`virq`) on `vcpu` (if private).
    pub fn map_hw_irq(&mut self, vcpu: VcpuId, virq: IrqId, hw_irq: IrqId) -> bool {
        let id = virq.as_usize();
        if id < NUM_PRIVATE_IRQS {
            if let Some(v) = self.vcpus.get_mut(vcpu.as_usize()) {
                v.hw_irq[id] = Some(hw_irq);
                return true;
            }
            false
        } else if id < self.num_irqs {
            self.spi_hw_irq[id] = Some(hw_irq);
            self.mapped_spis[id / 32] |= 1 << (id % 32);
            true
        } else {
            false
        }
    }

    /// Injects a virtual interrupt (`virq`) toward `vcpu` (for SGI/PPI) or the routed SPI target.
    #[inline]
    pub fn inject_irq(&mut self, vcpu: VcpuId, virq: IrqId, hw_irq: Option<IrqId>) -> bool {
        let id = virq.as_usize();
        if id >= self.num_irqs {
            return false;
        }
        if id < NUM_PRIVATE_IRQS {
            let vcpu_idx = vcpu.as_usize();
            let Some(state) = self.vcpus.get_mut(vcpu_idx) else {
                return false;
            };
            let bit = 1u32 << id;
            state.pending |= bit;
            if let Some(hw) = hw_irq {
                state.hw_irq[id] = Some(hw);
            }
            let hardware = state.hw_irq[id].is_some();
            if hardware {
                state.queued_hw[0] |= bit;
            }
            if vcpu_idx < 64 && (state.ready_private() & bit) != 0 {
                self.priv_ready_mask |= 1u64 << vcpu_idx;
            }
            // A physical arrival before the guest acknowledges an existing
            // software pending PPI must back that same LR, not queue a second
            // delivery. An active LR still retains its next occurrence.
            if hardware && state.live_lrs != 0 && state.invalidate_lrs(0, bit, LrChange::Refresh) {
                self.schedule_refresh(vcpu_idx);
            }
            true
        } else {
            let word = id >> 5;
            let bit = 1u32 << (id & 31);
            self.spi_pending[word] |= bit;
            if self.ready_spis(word) & bit != 0 {
                self.spi_pending_summary |= 1u32 << word;
            }
            if let Some(hw) = hw_irq {
                self.spi_hw_irq[id] = Some(hw);
                self.mapped_spis[word] |= bit;
            }
            if self.spi_hw_irq[id].is_some() {
                if let Some(state) = self.vcpus.get_mut(vcpu.as_usize()) {
                    state.queued_hw[word] |= bit;
                }
                if self.listed_spis[word] & bit != 0 {
                    let mut kicks = 0;
                    self.invalidate_spis(word, bit, LrChange::Refresh, |cpu| {
                        if cpu < 64 && cpu != vcpu.as_usize() {
                            kicks |= 1u64 << cpu;
                        }
                    });
                    self.deferred_kicks |= kicks;
                } else if self.spi_target[id] != vcpu && self.spi_delivery_enabled(virq) {
                    self.request_kick(self.spi_target[id].as_usize());
                }
            }
            true
        }
    }

    /// Injects a virtual SGI triggered by guest write to `ICC_SGI1R_EL1`.
    pub fn inject_sgi(&mut self, sender: VcpuId, sgi: Sgi1rValue) {
        self.inject_sgi_with_targets(sender, sgi, |_| {});
    }

    /// Injects an SGI and visits each addressed vCPU once, including a targeted
    /// self-interrupt. The caller can collect remote wakeups in the same pass.
    pub fn inject_sgi_with_targets(
        &mut self,
        sender: VcpuId,
        sgi: Sgi1rValue,
        mut on_target: impl FnMut(usize),
    ) {
        let intid = sgi.intid.as_u32();
        if intid >= 16 {
            return;
        }
        let bit = 1u32 << intid;
        let num_vcpus = self.vcpus.len();
        let mut deliver = |target_id: usize| {
            let s = &mut self.vcpus[target_id];
            if target_id != sender.as_usize() || s.listed_pending(0) & bit == 0 {
                s.pending |= bit;
            }
            if target_id < 64 && (s.ready_private() & bit) != 0 {
                self.priv_ready_mask |= 1u64 << target_id;
            }
            on_target(target_id);
        };
        if sgi.irm_broadcast {
            for target_id in 0..num_vcpus {
                if target_id != sender.as_usize() {
                    deliver(target_id);
                }
            }
        } else {
            // Flat single-cluster vCPU topology has Aff1 == Aff2 == Aff3 == 0.
            if sgi.aff1 != 0 || sgi.aff2 != 0 || sgi.aff3 != 0 {
                return;
            }
            let mut targets = sgi.target_list;
            while targets != 0 {
                let target_id = targets.trailing_zeros() as usize;
                targets &= targets - 1;
                if target_id < num_vcpus {
                    deliver(target_id);
                }
            }
        }
    }

    /// Lower a device's SPI line without clearing a guest ISPENDR latch.
    pub fn deassert_spi(&mut self, irq: IrqId) {
        let id = irq.as_usize();
        if !(NUM_PRIVATE_IRQS..self.num_irqs).contains(&id) {
            return;
        }
        let word = id / 32;
        let bit = 1 << (id % 32);
        if self.latched_spis[word] & bit != 0 {
            return;
        }
        if self.listed_latches[word] & bit != 0 {
            // The queued level goes away, but retain the latched LR.
            self.set_pending_state(VcpuId::BSP, irq, false);
        } else {
            self.clear_pending(VcpuId::BSP, irq);
        }
    }

    /// Clears a pending interrupt bit, including an explicit software latch.
    #[inline]
    pub fn clear_pending(&mut self, vcpu: VcpuId, virq: IrqId) {
        let id = virq.as_usize();
        if id < NUM_PRIVATE_IRQS {
            let vcpu_idx = vcpu.as_usize();
            if let Some(state) = self.vcpus.get_mut(vcpu_idx) {
                state.pending &= !(1 << id);
                if state.invalidate_lrs(0, 1 << id, LrChange::Cancel) {
                    self.schedule_refresh(vcpu_idx);
                    self.request_kick(vcpu_idx);
                }
                self.update_priv_summary(vcpu_idx);
            }
        } else if id < self.num_irqs {
            let word = id >> 5;
            let bit = 1u32 << (id & 31);
            self.spi_pending[word] &= !bit;
            self.latched_spis[word] &= !bit;
            let mut kicks = 0;
            self.invalidate_spis(word, bit, LrChange::Cancel, |cpu| {
                if cpu < 64 {
                    kicks |= 1u64 << cpu;
                }
            });
            self.deferred_kicks |= kicks;
            self.update_spi_summary(word);
        }
    }

    /// Returns whether an occurrence is queued in software. Guest MMIO reads
    /// also include pending occurrences already projected into an LR.
    pub fn is_pending(&self, vcpu: VcpuId, virq: IrqId) -> bool {
        self.test_irq_bit(vcpu, virq, |s| s.pending, &self.spi_pending)
    }

    /// Returns `true` if `virq` is enabled in the virtual GIC.
    pub fn is_enabled(&self, vcpu: VcpuId, virq: IrqId) -> bool {
        self.test_irq_bit(vcpu, virq, |s| s.enabled, &self.spi_enabled)
    }

    #[inline]
    fn distributor_enabled(&self) -> bool {
        self.gicd_ctlr & (gicd::CTLR_ENABLE_GRP1_NS | gicd::CTLR_ENABLE_GRP0) != 0
    }

    /// Whether a new SPI can be delivered without another distributor write.
    #[inline]
    pub fn spi_delivery_enabled(&self, irq: IrqId) -> bool {
        irq.is_spi() && self.distributor_enabled() && self.is_enabled(VcpuId::BSP, irq)
    }

    /// Returns the configured pending LR for an enabled one-to-one PPI on a
    /// dedicated vCPU. The caller owns the hardware LR and physical EOI.
    pub fn direct_ppi_lr(&self, vcpu: VcpuId, irq: IrqId) -> Option<ListRegister> {
        if !irq.is_ppi() || !self.is_enabled(vcpu, irq) {
            return None;
        }
        let state = self.vcpus.get(vcpu.as_usize())?;
        let id = irq.as_usize();
        if state.active & (1 << id) != 0 {
            return None;
        }
        Some(ListRegister {
            vintid: irq,
            pintid: Some(irq),
            priority: state.priority[id],
            group1: (state.group1 & (1 << id)) != 0,
            state: LrState::Pending,
            eoi_maintenance: false,
        })
    }

    #[inline]
    fn test_irq_bit(
        &self,
        vcpu: VcpuId,
        virq: IrqId,
        priv_word: fn(&VgicVcpuState) -> u32,
        spi_words: &[u32; WORDS_ALL],
    ) -> bool {
        let id = virq.as_usize();
        if id < NUM_PRIVATE_IRQS {
            self.vcpus
                .get(vcpu.as_usize())
                .is_some_and(|s| (priv_word(s) & (1 << id)) != 0)
        } else if id < self.num_irqs {
            (spi_words[id / 32] & (1u32 << (id % 32))) != 0
        } else {
            false
        }
    }

    /// Synchronizes completed/ejected List Registers back into `VirtualGicV3` state after
    /// a VM exit (`sync_from_lrs`), clearing finished active bits and retiring EOI'd LRs
    /// without clobbering newly arrived pending occurrences or duplicating resident pending LRs.
    #[inline]
    pub fn sync_from_lrs<L: GicV3HwLrs>(&mut self, vcpu: VcpuId, hw: &mut L) {
        let num_lrs = hw.num_lrs().min(16);
        let valid_mask = (1u64 << num_lrs) - 1;
        let eisr = hw.read_eisr() & valid_mask;
        let elrsr = hw.read_elrsr() & valid_mask;
        let cpu = vcpu.as_usize();
        let Some(state) = self.vcpus.get(cpu) else {
            return;
        };
        // Hardware-backed LRs do not signal EOI maintenance. A previously
        // occupied slot becoming empty is also a completed interrupt.
        let mut retired = state.live_lrs & (elrsr | eisr) as u16;
        let mut inspect = (eisr | ((!elrsr) & valid_mask)) as u16 & !retired;
        while retired != 0 {
            let slot = retired.trailing_zeros() as usize;
            retired &= retired - 1;
            if let Some(physical) = self.vcpus[cpu].deferred_dir[slot].take() {
                hw.deactivate(physical);
            }
            self.unlink_lr(cpu, slot);
            if eisr & (1 << slot) != 0 {
                hw.write_lr(slot, ListRegister::EMPTY);
            }
        }

        while inspect != 0 {
            let i = inspect.trailing_zeros() as usize;
            inspect &= inspect - 1;
            let bit = 1u64 << i;
            let lr = hw.read_lr(i);
            let id = lr.vintid.as_usize();
            if (eisr & bit) != 0 {
                if id < self.num_irqs {
                    self.set_active(vcpu, lr.vintid, false);
                }
                hw.write_lr(i, ListRegister::EMPTY);
                continue;
            }
            if matches!(lr.state, LrState::Invalid) {
                continue;
            }
            if id < self.num_irqs {
                let was_active = matches!(
                    self.vcpus[cpu].saved_lrs[i].state,
                    LrState::Active | LrState::PendingAndActive
                );
                if self.vcpus[cpu].live_lrs & (1 << i) != 0 {
                    let state = &mut self.vcpus[cpu];
                    state.saved_lrs[i].state = lr.state;
                    // Remote SGIs and doorbells can arrive before the owner
                    // has observed an acknowledge. Coalesce only while the
                    // original occurrence is still pending on this CPU.
                    if lr.state == LrState::Pending
                        && state.cancel_lrs & (1 << i) == 0
                        && state.queued_hw[id / 32] & (1 << (id % 32)) == 0
                        && (id < NUM_PRIVATE_IRQS || self.spi_hw_irq[id].is_none())
                        && self.is_pending(vcpu, lr.vintid)
                    {
                        if id >= NUM_PRIVATE_IRQS {
                            self.list_spi_latch(id);
                        }
                        self.set_pending_state(vcpu, lr.vintid, false);
                    }
                }
                let is_active = matches!(lr.state, LrState::Active | LrState::PendingAndActive);
                // Pending alone cannot clear an ISACTIVER write while a
                // remote CPU is waiting for us to withdraw the pending LR.
                if (is_active || was_active) && self.vcpus[cpu].deactivate_lrs & (1 << i) == 0 {
                    self.set_active(vcpu, lr.vintid, is_active);
                }
            }
        }
    }

    /// Allocates List Registers on `hw` for highest-priority enabled & pending virtual
    /// interrupts targeting `vcpu`. Evicts lower-priority `Pending`-only LRs if all LRs are
    /// occupied by less urgent pending IRQs, and enables `UIE` in `ICH_HCR_EL2` if pending
    /// IRQs spill past available LRs so a maintenance interrupt refills them on EOI.
    #[inline]
    pub fn sync_to_lrs<L: GicV3HwLrs>(&mut self, vcpu: VcpuId, hw: &mut L) {
        let vcpu_idx = vcpu.as_usize();
        if vcpu_idx >= self.vcpus.len() {
            return;
        }

        let refresh = if vcpu_idx < 64 {
            self.refresh_mask & (1 << vcpu_idx) != 0
        } else {
            self.vcpus[vcpu_idx].dirty_lrs != 0 || self.vcpus[vcpu_idx].release_words != 0
        };
        if refresh {
            self.refresh_lrs(vcpu, hw);
        }
        let spi_summary = if self.distributor_enabled() {
            self.spi_pending_summary
        } else {
            0
        };

        // O(1) L1-hot fast path: zero pending & enabled IRQs without touching heap `vcpus`.
        let has_priv = if vcpu_idx < 64 {
            (self.priv_ready_mask & (1u64 << vcpu_idx)) != 0
        } else {
            self.vcpus[vcpu_idx].ready_private() != 0
        };
        if !has_priv && spi_summary == 0 {
            ensure_hcr(hw, ich_hcr_el2::EN);
            return;
        }

        let priv_ready = if has_priv {
            self.vcpus[vcpu_idx].ready_private()
        } else {
            0
        };

        // Resolve a lone SPI before touching the hardware LR bank. Other vCPUs
        // can have resident LRs of their own while that SPI awaits its target.
        let single_spi = if !has_priv && spi_summary.is_power_of_two() {
            let word = spi_summary.trailing_zeros() as usize;
            let mask = self.ready_spis(word);
            if mask.is_power_of_two() {
                let id = (word << 5) + mask.trailing_zeros() as usize;
                if self.spi_target[id] != vcpu {
                    ensure_hcr(hw, ich_hcr_el2::EN);
                    return;
                }
                Some((word, mask, id))
            } else {
                None
            }
        } else {
            None
        };

        let num_lrs = hw.num_lrs().min(16);
        let valid_mask = (1u64 << num_lrs) - 1;
        let elrsr = hw.read_elrsr() & valid_mask;
        let free_mask = elrsr as u16;
        let occupied_mask = ((!elrsr) & valid_mask) as u16;

        // With a free slot and one candidate, only a duplicate check is needed.
        // Leave a second occurrence pending until its resident LR is retired.
        if free_mask != 0 {
            if let Some((word, mask, id)) = single_spi {
                if let Some(slot) = single_irq_slot(hw, free_mask, occupied_mask, id) {
                    self.spi_pending[word] &= !mask;
                    self.spi_pending_summary = 0; // Only enabled pending SPI in the VM.
                    let pintid = self.take_spi_hw(id);
                    self.install_lr(
                        vcpu_idx,
                        slot,
                        ListRegister {
                            vintid: IrqId::new(id as u32),
                            pintid,
                            priority: self.spi_priority[id],
                            group1: (self.spi_group1[word] & mask) != 0,
                            eoi_maintenance: pintid.is_none(),
                            state: LrState::Pending,
                        },
                        hw,
                    );
                }
                ensure_hcr(hw, ich_hcr_el2::EN);
                return;
            }
            if spi_summary == 0 && priv_ready.is_power_of_two() {
                let id = priv_ready.trailing_zeros() as usize;
                if let Some(slot) = single_irq_slot(hw, free_mask, occupied_mask, id) {
                    self.write_irq_to_lr(vcpu_idx, slot, id, hw);
                }
                ensure_hcr(hw, ich_hcr_el2::EN);
                return;
            }
        }

        self.sync_to_lrs_multi(
            vcpu,
            vcpu_idx,
            priv_ready,
            spi_summary,
            free_mask,
            occupied_mask,
            hw,
        );
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn sync_to_lrs_multi<L: GicV3HwLrs>(
        &mut self,
        vcpu: VcpuId,
        vcpu_idx: usize,
        priv_ready: u32,
        spi_summary: u32,
        mut free_mask: u16,
        mut occupied_mask: u16,
        hw: &mut L,
    ) {
        if occupied_mask == 0 {
            let mut top = TopKSelector::new(free_mask.count_ones() as usize);
            self.collect_candidates(vcpu, vcpu_idx, priv_ready, spi_summary, None, &mut top);
            self.commit_top_k(vcpu_idx, free_mask, &top, hw);
            return;
        }

        // Compact 32-byte (256-bit) resident bitset only initialized when LRs are occupied.
        let mut resident = [0u64; MAX_VGIC_IRQS / 64];
        let mut evictable = [(0usize, 0u8, IrqId::new(0)); 16];
        let mut evictable_len = 0usize;

        while occupied_mask != 0 {
            let i = occupied_mask.trailing_zeros() as usize;
            occupied_mask &= occupied_mask - 1;
            let lr = hw.read_lr(i);
            if matches!(lr.state, LrState::Invalid) {
                free_mask |= 1 << i;
            } else {
                let id = lr.vintid.as_usize();
                if id < MAX_VGIC_IRQS {
                    resident[id >> 6] |= 1u64 << (id & 63);
                }
                if matches!(lr.state, LrState::Pending) {
                    evictable[evictable_len] = (i, lr.priority, lr.vintid);
                    evictable_len += 1;
                }
            }
        }

        // Free slots and evictable pending slots form one budget. Otherwise
        // one free slot can hide a second urgent IRQ behind less urgent LRs.
        let mut top = TopKSelector::new(free_mask.count_ones() as usize + evictable_len);
        self.collect_candidates(
            vcpu,
            vcpu_idx,
            priv_ready,
            spi_summary,
            Some(&resident),
            &mut top,
        );
        let mut any_spill = top.overflow;
        for idx in 0..top.len {
            let (cand_prio, cand_id) = top.get(idx);
            if free_mask != 0 {
                let slot = free_mask.trailing_zeros() as usize;
                free_mask &= free_mask - 1;
                self.write_irq_to_lr(vcpu_idx, slot, cand_id, hw);
                continue;
            }
            // Find the lowest-urgency (highest numeric priority) evictable Pending LR
            let mut worst_pos = None;
            let mut worst_prio = cand_prio;
            for (pos, &(_lr_idx, lr_prio, _vintid)) in evictable[..evictable_len].iter().enumerate()
            {
                if lr_prio > worst_prio {
                    worst_prio = lr_prio;
                    worst_pos = Some(pos);
                }
            }
            if let Some(pos) = worst_pos {
                let (lr_idx, _lr_prio, evicted_irq) = evictable[pos];
                evictable_len -= 1;
                evictable[pos] = evictable[evictable_len];
                self.requeue_lr(vcpu, lr_idx, evicted_irq);
                self.unlink_lr(vcpu_idx, lr_idx);
                self.write_irq_to_lr(vcpu_idx, lr_idx, cand_id, hw);
                any_spill = true;
            } else {
                any_spill = true;
                break;
            }
        }

        let target_hcr = if any_spill {
            ich_hcr_el2::EN | ich_hcr_el2::UIE
        } else {
            ich_hcr_el2::EN
        };
        ensure_hcr(hw, target_hcr);
    }

    #[inline(always)]
    fn collect_candidates(
        &self,
        vcpu: VcpuId,
        vcpu_idx: usize,
        priv_ready: u32,
        spi_summary: u32,
        resident: Option<&[u64; MAX_VGIC_IRQS / 64]>,
        top: &mut TopKSelector,
    ) {
        let mut bits = priv_ready;
        while bits != 0 {
            let id = bits.trailing_zeros() as usize;
            bits &= bits - 1;
            if let Some(res) = resident {
                if (res[id >> 6] & (1u64 << (id & 63))) != 0 {
                    continue;
                }
            }
            top.push(self.vcpus[vcpu_idx].priority[id], id);
        }

        let mut summary = spi_summary;
        while summary != 0 {
            let word = summary.trailing_zeros() as usize;
            summary &= summary - 1;
            let mut spi_bits = self.ready_spis(word);
            while spi_bits != 0 {
                let bit_idx = spi_bits.trailing_zeros() as usize;
                spi_bits &= spi_bits - 1;
                let id = word * 32 + bit_idx;
                if self.spi_target[id] != vcpu {
                    continue;
                }
                if let Some(res) = resident {
                    if (res[id >> 6] & (1u64 << (id & 63))) != 0 {
                        continue;
                    }
                }
                top.push(self.spi_priority[id], id);
            }
        }
    }

    #[inline(always)]
    fn write_irq_to_lr<L: GicV3HwLrs>(
        &mut self,
        vcpu_idx: usize,
        lr_idx: usize,
        id: usize,
        hw: &mut L,
    ) {
        let (pintid, group1, priority) = if id < NUM_PRIVATE_IRQS {
            let res = {
                let vs = &mut self.vcpus[vcpu_idx];
                let bit = 1 << id;
                vs.pending &= !bit;
                let pintid = if vs.queued_hw[0] & bit != 0 {
                    vs.queued_hw[0] &= !bit;
                    vs.hw_irq[id]
                } else {
                    None
                };
                (pintid, (vs.group1 & bit) != 0, vs.priority[id])
            };
            self.update_priv_summary(vcpu_idx);
            res
        } else {
            let word = id >> 5;
            let bit = 1u32 << (id & 31);
            self.spi_pending[word] &= !bit;
            self.update_spi_summary(word);
            (
                self.take_spi_hw(id),
                (self.spi_group1[word] & bit) != 0,
                self.spi_priority[id],
            )
        };
        self.install_lr(
            vcpu_idx,
            lr_idx,
            ListRegister {
                vintid: IrqId::new(id as u32),
                pintid,
                priority,
                group1,
                eoi_maintenance: pintid.is_none(),
                state: LrState::Pending,
            },
            hw,
        );
    }

    #[inline(always)]
    fn commit_top_k<L: GicV3HwLrs>(
        &mut self,
        vcpu_idx: usize,
        mut free_mask: u16,
        top: &TopKSelector,
        hw: &mut L,
    ) {
        for idx in 0..top.len {
            let (_prio, id) = top.get(idx);
            let lr_idx = free_mask.trailing_zeros() as usize;
            free_mask &= free_mask - 1;
            self.write_irq_to_lr(vcpu_idx, lr_idx, id, hw);
        }

        let target_hcr = if top.overflow {
            ich_hcr_el2::EN | ich_hcr_el2::UIE
        } else {
            ich_hcr_el2::EN
        };
        ensure_hcr(hw, target_hcr);
    }

    /// Handles a GICv3 maintenance interrupt by retiring completed LRs and refilling pending IRQs.
    pub fn handle_maintenance_irq<L: GicV3HwLrs>(&mut self, vcpu: VcpuId, hw: &mut L) {
        self.sync_from_lrs(vcpu, hw);
        self.sync_to_lrs(vcpu, hw);
    }

    #[inline]
    fn resolve_irouter_target(&self, val: u64) -> VcpuId {
        // 1-of-N (IRM=1) routes to BSP; specific affinity matches Aff3/2/1==0 and Aff0 < num_vcpus.
        if (val & gicd::IROUTER_IRM) != 0 {
            return VcpuId::BSP;
        }
        let upper_aff = val & 0x00FF_00FF_FF00;
        let target_aff0 = (val & 0xFF) as usize;
        if upper_aff == 0 && target_aff0 < self.vcpus.len() {
            VcpuId::new(target_aff0 as u16)
        } else {
            VcpuId::BSP
        }
    }

    /// Emulates a guest read from virtual `GICD` MMIO at `offset` (8/16/32/64-bit).
    pub fn emulate_gicd_read(&self, offset: usize, size_bytes: u8) -> u64 {
        if (gicd::IROUTER..0x8000).contains(&offset) {
            let rel = offset - gicd::IROUTER;
            let intid = rel / 8;
            if intid < 32 || intid >= self.num_irqs {
                return 0;
            }
            return match size_bytes {
                8 if (rel & 7) == 0 => self.spi_irouter[intid],
                4 if (rel & 7) == 0 => self.spi_irouter[intid] & 0xFFFF_FFFF,
                4 if (rel & 7) == 4 => self.spi_irouter[intid] >> 32,
                _ => 0,
            };
        }

        let num_words = self.num_irqs / 32;
        let bitmap_bytes = num_words * 4;
        match offset {
            gicd::CTLR => self.gicd_ctlr as u64,
            gicd::TYPER => {
                let it_lines = (num_words - 1) as u32 & 0x1F;
                let cpu_num = ((self.vcpus.len().saturating_sub(1)) as u32 & 0x7) << 5;
                (it_lines | cpu_num | (9 << 19)) as u64 // 10-bit INTIDs
            }
            gicd::IIDR => 0x0100_043B, // ARM GICv3 ID
            gicd::PIDR2 => gicd::PIDR2_ARCH_REV_GICV3 as u64,
            o if (gicd::IGROUPR..gicd::IGROUPR + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::IGROUPR) / 4;
                self.spi_group1.get(w).copied().unwrap_or(0) as u64
            }
            o if (gicd::ISENABLER..gicd::ISENABLER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ISENABLER) / 4;
                self.spi_enabled.get(w).copied().unwrap_or(0) as u64
            }
            o if (gicd::ICENABLER..gicd::ICENABLER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ICENABLER) / 4;
                self.spi_enabled.get(w).copied().unwrap_or(0) as u64
            }
            o if (gicd::ISPENDR..gicd::ISPENDR + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ISPENDR) / 4;
                self.pending_spis(w) as u64
            }
            o if (gicd::ICPENDR..gicd::ICPENDR + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ICPENDR) / 4;
                self.pending_spis(w) as u64
            }
            o if (gicd::ISACTIVER..gicd::ISACTIVER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ISACTIVER) / 4;
                self.spi_active.get(w).copied().unwrap_or(0) as u64
            }
            o if (gicd::ICACTIVER..gicd::ICACTIVER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ICACTIVER) / 4;
                self.spi_active.get(w).copied().unwrap_or(0) as u64
            }
            o if (gicd::IPRIORITYR..gicd::IPRIORITYR + self.num_irqs).contains(&o) => {
                let base = o - gicd::IPRIORITYR;
                read_priority_le(&self.spi_priority[..self.num_irqs], base, size_bytes) as u64
            }
            o if (gicd::ICFGR..gicd::ICFGR + num_words * 8).contains(&o) => {
                let reg_idx = (o - gicd::ICFGR) / 4;
                let word = reg_idx / 2;
                let half = (reg_idx % 2) * 16;
                let bits = (self.spi_edge.get(word).copied().unwrap_or(0) >> half) & 0xFFFF;
                expand_16_to_32_icfgr(bits) as u64
            }
            _ => 0,
        }
    }

    /// Emulates a guest write to virtual `GICD` MMIO at `offset`.
    pub fn emulate_gicd_write(&mut self, offset: usize, size_bytes: u8, val: u64) {
        self.emulate_gicd_write_with_targets(offset, size_bytes, val, |_| {});
    }

    fn notify_spis(&self, word: usize, changed: u32, mut on_target: impl FnMut(usize)) {
        if !self.distributor_enabled() {
            return;
        }
        let mut bits = changed & self.ready_spis(word);
        while bits != 0 {
            let id = word * 32 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            on_target(self.spi_target[id].as_usize());
        }
    }

    /// Report the vCPUs whose pending SPIs need delivery or withdrawal.
    /// An affected CPU may be running with no further traps of its own.
    pub fn emulate_gicd_write_with_targets(
        &mut self,
        offset: usize,
        size_bytes: u8,
        val: u64,
        mut on_target: impl FnMut(usize),
    ) {
        if (gicd::IROUTER..0x8000).contains(&offset) {
            let rel = offset - gicd::IROUTER;
            let intid = rel / 8;
            if intid < 32 || intid >= self.num_irqs {
                return;
            }
            let updated = match size_bytes {
                8 if (rel & 7) == 0 => val,
                4 if (rel & 7) == 0 => {
                    (self.spi_irouter[intid] & !0xFFFF_FFFF) | (val & 0xFFFF_FFFF)
                }
                4 if (rel & 7) == 4 => (self.spi_irouter[intid] & 0xFFFF_FFFF) | (val << 32),
                _ => return,
            };
            self.spi_irouter[intid] = updated;
            let target = self.resolve_irouter_target(updated);
            if self.spi_target[intid] != target {
                self.spi_target[intid] = target;
                let word = intid / 32;
                let bit = 1 << (intid % 32);
                self.invalidate_spis(word, bit, LrChange::Refresh, &mut on_target);
                self.notify_spis(word, bit, &mut on_target);
            }
            return;
        }

        let v32 = val as u32;
        let num_words = self.num_irqs / 32;
        let bitmap_bytes = num_words * 4;
        match offset {
            gicd::CTLR => {
                let was_enabled = self.distributor_enabled();
                self.gicd_ctlr = (v32 & (gicd::CTLR_ENABLE_GRP0 | gicd::CTLR_ENABLE_GRP1_NS))
                    | gicd::CTLR_ARE_NS;
                if was_enabled && !self.distributor_enabled() {
                    for word in 1..num_words {
                        self.invalidate_spis(word, u32::MAX, LrChange::Refresh, &mut on_target);
                    }
                } else if !was_enabled && self.distributor_enabled() {
                    let mut words = self.spi_pending_summary;
                    while words != 0 {
                        self.notify_spis(words.trailing_zeros() as usize, u32::MAX, &mut on_target);
                        words &= words - 1;
                    }
                }
            }
            o if (gicd::IGROUPR..gicd::IGROUPR + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::IGROUPR) / 4;
                if w >= 1 && w < num_words {
                    let changed = self.spi_group1[w] ^ v32;
                    self.spi_group1[w] = v32;
                    self.invalidate_spis(w, changed, LrChange::Refresh, &mut on_target);
                }
            }
            o if (gicd::ISENABLER..gicd::ISENABLER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ISENABLER) / 4;
                if w >= 1 && w < num_words {
                    let changed = v32 & !self.spi_enabled[w];
                    self.spi_enabled[w] |= v32;
                    self.update_spi_summary(w);
                    self.notify_spis(w, changed, &mut on_target);
                }
            }
            o if (gicd::ICENABLER..gicd::ICENABLER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ICENABLER) / 4;
                if w >= 1 && w < num_words {
                    self.spi_enabled[w] &= !v32;
                    self.invalidate_spis(w, v32, LrChange::Refresh, &mut on_target);
                    self.update_spi_summary(w);
                }
            }
            o if (gicd::ISPENDR..gicd::ISPENDR + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ISPENDR) / 4;
                if w >= 1 && w < num_words {
                    // The remote owner may have acknowledged a listed SPI
                    // without an intervening trap. Let it coalesce only if
                    // its actual LR is still pending.
                    let changed = v32 & !self.spi_pending[w];
                    self.spi_pending[w] |= changed;
                    self.latched_spis[w] |= v32;
                    self.invalidate_spis(w, changed, LrChange::Repend, &mut on_target);
                    self.update_spi_summary(w);
                    self.notify_spis(w, changed, &mut on_target);
                }
            }
            o if (gicd::ICPENDR..gicd::ICPENDR + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ICPENDR) / 4;
                if w >= 1 && w < num_words {
                    self.spi_pending[w] &= !v32;
                    self.latched_spis[w] &= !v32;
                    self.invalidate_spis(w, v32, LrChange::Cancel, &mut on_target);
                    self.update_spi_summary(w);
                }
            }
            o if (gicd::ISACTIVER..gicd::ISACTIVER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ISACTIVER) / 4;
                if w >= 1 && w < num_words {
                    self.spi_active[w] |= v32;
                    self.invalidate_spis(w, v32, LrChange::SetActive, &mut on_target);
                    self.update_spi_summary(w);
                }
            }
            o if (gicd::ICACTIVER..gicd::ICACTIVER + bitmap_bytes).contains(&o) => {
                let w = (o - gicd::ICACTIVER) / 4;
                if w >= 1 && w < num_words {
                    let cleared = self.spi_active[w] & v32;
                    self.spi_active[w] &= !v32;
                    self.invalidate_spis(w, v32, LrChange::ClearActive, &mut on_target);
                    self.update_spi_summary(w);
                    self.notify_spis(w, cleared, &mut on_target);
                }
            }
            o if (gicd::IPRIORITYR..gicd::IPRIORITYR + self.num_irqs).contains(&o) => {
                let base = o - gicd::IPRIORITYR;
                if base >= 32 {
                    let mut changed = write_priority_le(
                        &mut self.spi_priority[..self.num_irqs],
                        base,
                        size_bytes,
                        v32,
                    );
                    while changed != 0 {
                        let id = base + changed.trailing_zeros() as usize;
                        changed &= changed - 1;
                        let (word, bit) = (id / 32, 1 << (id % 32));
                        self.invalidate_spis(word, bit, LrChange::Refresh, &mut on_target);
                        // A spilled IRQ has no LR to invalidate. Its new priority
                        // may now outrank every LR on a remote CPU.
                        self.notify_spis(word, bit, &mut on_target);
                    }
                }
            }
            o if (gicd::ICFGR..gicd::ICFGR + num_words * 8).contains(&o) => {
                let reg_idx = (o - gicd::ICFGR) / 4;
                let word = reg_idx / 2;
                if word >= 1 && word < num_words {
                    let half = (reg_idx % 2) * 16;
                    let compressed = compress_32_to_16_icfgr(v32);
                    self.spi_edge[word] =
                        (self.spi_edge[word] & !(0xFFFF << half)) | (compressed << half);
                }
            }
            _ => {}
        }
    }

    /// Emulates a guest read from virtual `GICR` MMIO for `target_vcpu` at `offset`.
    pub fn emulate_gicr_read(&self, target_vcpu: VcpuId, offset: usize) -> u64 {
        self.emulate_gicr_read_sized(target_vcpu, offset, 4)
    }

    /// Emulates a sized guest read (1/2/4/8 bytes) from virtual `GICR` MMIO for `target_vcpu`.
    pub fn emulate_gicr_read_sized(
        &self,
        target_vcpu: VcpuId,
        offset: usize,
        size_bytes: u8,
    ) -> u64 {
        let Some(state) = self.vcpus.get(target_vcpu.as_usize()) else {
            return 0;
        };
        match offset {
            gicr::CTLR => 0,
            gicr::IIDR => 0x0100_043B,
            gicr::PIDR2 => gicr::PIDR2_ARCH_REV_GICV3 as u64,
            gicr::TYPER => {
                let is_last = if target_vcpu.as_usize() + 1 == self.vcpus.len() {
                    gicr::TYPER_LAST
                } else {
                    0
                };
                let proc_num = (target_vcpu.as_u16() as u64) << 8;
                let aff = (target_vcpu.as_u16() as u64) << 32;
                if size_bytes == 8 {
                    aff | proc_num | is_last
                } else {
                    proc_num | is_last
                }
            }
            o if o == gicr::TYPER + 4 => target_vcpu.as_u16() as u64,
            gicr::WAKER => 0,
            gicr::IGROUPR0 => state.group1 as u64,
            gicr::ISENABLER0 | gicr::ICENABLER0 => state.enabled as u64,
            gicr::ISPENDR0 | gicr::ICPENDR0 => (state.pending | state.listed_pending(0)) as u64,
            gicr::ISACTIVER0 | gicr::ICACTIVER0 => state.active as u64,
            o if (gicr::IPRIORITYR0..gicr::IPRIORITYR0 + 32).contains(&o) => {
                read_priority_le(&state.priority, o - gicr::IPRIORITYR0, size_bytes) as u64
            }
            gicr::ICFGR0 => expand_16_to_32_icfgr(state.edge_triggered & 0xFFFF) as u64,
            o if o == gicr::ICFGR0 + 4 => {
                expand_16_to_32_icfgr((state.edge_triggered >> 16) & 0xFFFF) as u64
            }
            _ => 0,
        }
    }

    /// Emulates a guest write to virtual `GICR` MMIO for `target_vcpu` at `offset`.
    pub fn emulate_gicr_write(&mut self, target_vcpu: VcpuId, offset: usize, val: u64) {
        self.emulate_gicr_write_sized(target_vcpu, offset, 4, val);
    }

    /// Emulates a sized guest write (1/2/4/8 bytes) to virtual `GICR` MMIO for `target_vcpu`.
    pub fn emulate_gicr_write_sized(
        &mut self,
        target_vcpu: VcpuId,
        offset: usize,
        size_bytes: u8,
        val: u64,
    ) {
        self.emulate_gicr_write_and_notify(target_vcpu, offset, size_bytes, val);
    }

    /// Return whether an owning vCPU must be kicked to deliver or withdraw a private IRQ.
    pub fn emulate_gicr_write_and_notify(
        &mut self,
        target_vcpu: VcpuId,
        offset: usize,
        size_bytes: u8,
        val: u64,
    ) -> bool {
        let vcpu_idx = target_vcpu.as_usize();
        let Some(state) = self.vcpus.get_mut(vcpu_idx) else {
            return false;
        };
        let before = state.ready_private();
        let dirty = state.dirty_lrs;
        let releases = state.release_words;
        let v32 = val as u32;
        let mut touch_summary = false;
        let mut reprioritized = 0;
        match offset {
            gicr::IGROUPR0 => {
                state.invalidate_lrs(0, state.group1 ^ v32, LrChange::Refresh);
                state.group1 = v32;
            }
            gicr::ISENABLER0 => {
                state.enabled |= v32;
                touch_summary = true;
            }
            gicr::ICENABLER0 => {
                state.enabled &= !v32 | 0xFFFF; // SGIs remain enabled
                state.invalidate_lrs(0, v32 & !0xFFFF, LrChange::Refresh);
                touch_summary = true;
            }
            gicr::ISPENDR0 => {
                state.invalidate_lrs(0, v32 & !state.pending, LrChange::Repend);
                state.pending |= v32;
                touch_summary = true;
            }
            gicr::ICPENDR0 => {
                state.pending &= !v32;
                state.invalidate_lrs(0, v32, LrChange::Cancel);
                touch_summary = true;
            }
            gicr::ISACTIVER0 => {
                state.active |= v32;
                state.invalidate_lrs(0, v32, LrChange::SetActive);
                touch_summary = true;
            }
            gicr::ICACTIVER0 => {
                state.active &= !v32;
                state.invalidate_lrs(0, v32, LrChange::ClearActive);
                touch_summary = true;
            }
            o if (gicr::IPRIORITYR0..gicr::IPRIORITYR0 + 32).contains(&o) => {
                let base = o - gicr::IPRIORITYR0;
                reprioritized =
                    write_priority_le(&mut state.priority, base, size_bytes, v32) << base;
                state.invalidate_lrs(0, reprioritized, LrChange::Refresh);
            }
            o if o == gicr::ICFGR0 + 4 => {
                let ppi_edge = compress_32_to_16_icfgr(v32);
                state.edge_triggered = (state.edge_triggered & 0xFFFF) | (ppi_edge << 16);
            }
            _ => {}
        }
        let refresh = state.dirty_lrs != dirty || state.release_words != releases;
        let notify = (state.ready_private() & (!before | reprioritized)) != 0 || refresh;
        if refresh {
            self.schedule_refresh(vcpu_idx);
        }
        if touch_summary {
            self.update_priv_summary(vcpu_idx);
        }
        notify
    }

    /// Returns the configured [`TriggerMode`] for `virq` on `vcpu`.
    pub fn trigger_mode(&self, vcpu: VcpuId, virq: IrqId) -> TriggerMode {
        let id = virq.as_usize();
        let is_edge = if id < NUM_PRIVATE_IRQS {
            self.vcpus
                .get(vcpu.as_usize())
                .is_some_and(|s| (s.edge_triggered & (1 << id)) != 0)
        } else if id < self.num_irqs {
            (self.spi_edge[id / 32] & (1u32 << (id % 32))) != 0
        } else {
            false
        };
        if is_edge {
            TriggerMode::Edge
        } else {
            TriggerMode::Level
        }
    }

    #[inline(always)]
    fn set_pending_state(&mut self, vcpu: VcpuId, virq: IrqId, pending: bool) {
        let id = virq.as_usize();
        if id < NUM_PRIVATE_IRQS {
            let vcpu_idx = vcpu.as_usize();
            if let Some(s) = self.vcpus.get_mut(vcpu_idx) {
                set_bit_u32(&mut s.pending, 1 << id, pending);
                self.update_priv_summary(vcpu_idx);
            }
        } else if id < self.num_irqs {
            let word = id >> 5;
            set_bit_u32(&mut self.spi_pending[word], 1u32 << (id & 31), pending);
            self.update_spi_summary(word);
        }
    }

    #[inline(always)]
    fn set_active(&mut self, vcpu: VcpuId, virq: IrqId, active: bool) {
        let id = virq.as_usize();
        if id < NUM_PRIVATE_IRQS {
            if let Some(s) = self.vcpus.get_mut(vcpu.as_usize()) {
                set_bit_u32(&mut s.active, 1 << id, active);
                self.update_priv_summary(vcpu.as_usize());
            }
        } else if id < self.num_irqs {
            set_bit_u32(&mut self.spi_active[id / 32], 1u32 << (id % 32), active);
            self.update_spi_summary(id / 32);
        }
    }
}

#[inline(always)]
fn single_irq_slot<L: GicV3HwLrs>(
    hw: &L,
    free: u16,
    mut occupied: u16,
    id: usize,
) -> Option<usize> {
    debug_assert_ne!(free, 0);
    if occupied == 0 {
        return Some(0);
    }
    while occupied != 0 {
        let lr = hw.read_lr(occupied.trailing_zeros() as usize);
        if lr.state != LrState::Invalid && lr.vintid.as_usize() == id {
            return None;
        }
        occupied &= occupied - 1;
    }
    Some(free.trailing_zeros() as usize)
}

#[inline(always)]
fn ensure_hcr<L: GicV3HwLrs>(hw: &mut L, target_hcr: u64) {
    if hw.read_hcr() != target_hcr {
        hw.write_hcr(target_hcr);
    }
}

#[inline(always)]
fn set_bit_u32(word: &mut u32, bit: u32, val: bool) {
    if val {
        *word |= bit;
    } else {
        *word &= !bit;
    }
}

struct TopKSelector {
    entries: [MaybeUninit<(u8, usize)>; 16],
    len: usize,
    cap: usize,
    overflow: bool,
}

impl TopKSelector {
    #[inline(always)]
    const fn new(cap: usize) -> Self {
        Self {
            entries: [const { MaybeUninit::uninit() }; 16],
            len: 0,
            cap,
            overflow: false,
        }
    }

    #[inline(always)]
    fn get(&self, idx: usize) -> (u8, usize) {
        debug_assert!(idx < self.len);
        // SAFETY: All indices `< self.len` were initialized in `push`.
        unsafe { self.entries[idx].assume_init() }
    }

    #[inline(always)]
    fn insert_sorted(&mut self, mut pos: usize, prio: u8, id: usize) {
        while pos > 0 {
            let prev = self.get(pos - 1);
            if prio >= prev.0 {
                break;
            }
            self.entries[pos].write(prev);
            pos -= 1;
        }
        self.entries[pos].write((prio, id));
    }

    #[inline(always)]
    fn push(&mut self, prio: u8, id: usize) {
        if self.cap == 0 {
            self.overflow = true;
            return;
        }
        if self.len < self.cap {
            let pos = self.len;
            self.insert_sorted(pos, prio, id);
            self.len += 1;
            return;
        }
        self.overflow = true;
        if prio < self.get(self.cap - 1).0 {
            self.insert_sorted(self.cap - 1, prio, id);
        }
    }
}

fn read_priority_le(bytes: &[u8], offset: usize, size_bytes: u8) -> u32 {
    match size_bytes {
        1 => bytes.get(offset).copied().unwrap_or(0) as u32,
        2 if offset + 2 <= bytes.len() => {
            u16::from_le_bytes([bytes[offset], bytes[offset + 1]]) as u32
        }
        _ => read_u32_le(bytes, offset),
    }
}

/// Return a mask of changed INTIDs relative to the first byte written.
fn write_priority_le(bytes: &mut [u8], offset: usize, size_bytes: u8, val: u32) -> u32 {
    let width = match size_bytes {
        1 => 1,
        2 => 2,
        _ => 4,
    };
    let Some(slots) = bytes.get_mut(offset..offset + width) else {
        return 0;
    };
    let mut changed = 0;
    for (i, (slot, value)) in slots.iter_mut().zip(val.to_le_bytes()).enumerate() {
        if *slot != value {
            *slot = value;
            changed |= 1 << i;
        }
    }
    changed
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    if offset + 4 > bytes.len() {
        return 0;
    }
    u32::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn expand_16_to_32_icfgr(bits16: u32) -> u32 {
    let mut out = 0u32;
    for i in 0..16 {
        if (bits16 & (1 << i)) != 0 {
            out |= 0b10 << (i * 2);
        }
    }
    out
}

fn compress_32_to_16_icfgr(val32: u32) -> u32 {
    let mut out = 0u32;
    for i in 0..16 {
        if (val32 & (0b10 << (i * 2))) != 0 {
            out |= 1 << i;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_ppi_lr_uses_guest_enable_priority_and_group() {
        let mut vgic = VirtualGicV3::new(1, 64);
        let cpu = VcpuId::BSP;
        let timer = IrqId::new(27);

        assert_eq!(vgic.direct_ppi_lr(cpu, timer), None);
        vgic.emulate_gicr_write_sized(cpu, gicr::ISENABLER0, 4, 1 << 27);
        vgic.emulate_gicr_write_sized(cpu, gicr::IPRIORITYR0 + 27, 1, 0x60);
        let lr = vgic.direct_ppi_lr(cpu, timer).unwrap();
        assert_eq!(lr.vintid, timer);
        assert_eq!(lr.pintid, Some(timer));
        assert_eq!(lr.priority, 0x60);
        assert!(lr.group1);
        assert_eq!(lr.state, LrState::Pending);
        assert!(!lr.eoi_maintenance);
        vgic.emulate_gicr_write_sized(cpu, gicr::ICENABLER0, 4, 1 << 27);
        assert_eq!(vgic.direct_ppi_lr(cpu, timer), None);
    }

    struct MockLrs {
        num_lrs: usize,
        elrsr_reads: core::cell::Cell<usize>,
        hcr: u64,
        eisr: u64,
        deactivated: Vec<IrqId>,
        lrs: [ListRegister; 16],
    }

    impl MockLrs {
        fn new(num_lrs: usize) -> Self {
            Self {
                num_lrs,
                elrsr_reads: core::cell::Cell::new(0),
                hcr: 0,
                eisr: 0,
                deactivated: Vec::new(),
                lrs: [ListRegister::EMPTY; 16],
            }
        }
    }

    impl GicV3HwLrs for MockLrs {
        fn num_lrs(&self) -> usize {
            self.num_lrs
        }
        fn read_hcr(&self) -> u64 {
            self.hcr
        }
        fn write_hcr(&mut self, val: u64) {
            self.hcr = val;
        }
        fn read_eisr(&self) -> u64 {
            self.eisr
        }
        fn read_elrsr(&self) -> u64 {
            self.elrsr_reads.set(self.elrsr_reads.get() + 1);
            let mut mask = 0u64;
            for i in 0..self.num_lrs {
                if matches!(self.lrs[i].state, LrState::Invalid) {
                    mask |= 1 << i;
                }
            }
            mask
        }
        fn read_lr(&self, idx: usize) -> ListRegister {
            self.lrs[idx]
        }
        fn deactivate(&mut self, irq: IrqId) {
            self.deactivated.push(irq);
        }
        fn write_lr(&mut self, idx: usize, lr: ListRegister) {
            self.lrs[idx] = lr;
        }
    }

    #[test]
    fn resident_spi_matches_two_cpu_pending_and_active_model() {
        let mut gic = VirtualGicV3::new(2, 64);
        let mut banks = [MockLrs::new(1), MockLrs::new(1)];
        let (mut distributor, mut enabled, mut pending) = (false, false, false);
        let mut active: Option<usize> = None;
        let mut target = 0;
        let mut priority = 0xa0;
        let mut seed = 0x6972_7133_u32;
        // The model has a *single* pending bit and a separate active owner.
        // Alternate bank order, including syncing the new target first.
        for step in 0..16_384 {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            match seed % 12 {
                0 => {
                    distributor = !distributor;
                    gic.emulate_gicd_write(gicd::CTLR, 4, u64::from(distributor) << 1);
                }
                1 => {
                    enabled = !enabled;
                    let reg = if enabled {
                        gicd::ISENABLER
                    } else {
                        gicd::ICENABLER
                    };
                    gic.emulate_gicd_write(reg + 4, 4, 2);
                }
                2 => {
                    pending = false;
                    gic.emulate_gicd_write(gicd::ICPENDR + 4, 4, 2);
                }
                3 | 4 => {
                    target ^= 1;
                    gic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, target as u64);
                }
                5 => {
                    priority = (seed >> 16) as u8;
                    gic.emulate_gicd_write(gicd::IPRIORITYR + 33, 1, priority as u64);
                }
                6 | 7 => {
                    if let Some(owner) = active.take() {
                        banks[owner].eisr = 1;
                    } else if distributor && enabled && pending {
                        banks[target].lrs[0].state = LrState::Active;
                        active = Some(target);
                        pending = false;
                    }
                }
                8 => {
                    // A pending SPI survives power-off and first re-entry.
                    gic.retire_lrs(VcpuId::new(target as u16));
                    banks[target] = MockLrs::new(1);
                    if active == Some(target) {
                        active = None;
                    }
                }
                _ => {
                    pending = true;
                    gic.emulate_gicd_write(gicd::ISPENDR + 4, 4, 2);
                }
            }
            for index in [step % 2, 1 - step % 2] {
                let cpu = VcpuId::new(index as u16);
                gic.sync_from_lrs(cpu, &mut banks[index]);
                banks[index].eisr = 0;
                gic.sync_to_lrs(cpu, &mut banks[index]);
            }
            let kicks = gic.take_deferred_kicks();
            assert!(kicks == 0 || kicks == 1 << target);
            if kicks != 0 {
                gic.sync_to_lrs(VcpuId::new(target as u16), &mut banks[target]);
            }
            assert_eq!(
                gic.emulate_gicd_read(gicd::ISPENDR + 4, 4),
                u64::from(pending) << 1,
                "step {step}"
            );
            assert_eq!(
                gic.emulate_gicd_read(gicd::ISACTIVER + 4, 4),
                u64::from(active.is_some()) << 1
            );
            for (index, bank) in banks.iter().enumerate() {
                let expected = if active == Some(index) {
                    LrState::Active
                } else if active.is_none() && target == index && pending && enabled && distributor {
                    assert_eq!(bank.lrs[0].priority, priority);
                    LrState::Pending
                } else {
                    LrState::Invalid
                };
                assert_eq!(bank.lrs[0].state, expected, "step {step}, vCPU {index}");
            }
        }
    }

    #[test]
    fn remote_priority_writes_reconsider_spilled_irqs_only_for_changed_targets() {
        let mut gic = VirtualGicV3::new(2, 64);
        let mut hw = MockLrs::new(1);
        let cpu = VcpuId::new(1);
        gic.inject_irq(cpu, IrqId::new(7), None);
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(7));

        // While disabled a priority change alone cannot deliver PPI 23.
        gic.emulate_gicr_write(cpu, gicr::ISPENDR0, 1 << 23);
        let priority = gicr::IPRIORITYR0 + 20;
        assert!(!gic.emulate_gicr_write_and_notify(cpu, priority, 4, 0xb0a0_a0a0));
        gic.emulate_gicr_write(cpu, gicr::ISENABLER0, 1 << 23);
        gic.sync_to_lrs(cpu, &mut hw);
        assert!(gic.is_pending(cpu, IrqId::new(23)));
        assert!(gic.emulate_gicr_write_and_notify(cpu, priority, 4, 0x40a0_a0a0));
        assert!(!gic.emulate_gicr_write_and_notify(cpu, priority, 4, 0x40a0_a0a0));
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(23));

        // Both SPI 32 and 33 are pending, but only 33's priority changes.
        gic.emulate_gicd_write(gicd::CTLR, 4, 2);
        gic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, 1);
        gic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 3);
        gic.emulate_gicd_write(gicd::ISPENDR + 4, 4, 3);
        gic.sync_to_lrs(cpu, &mut hw);
        assert!(gic.is_pending(cpu, IrqId::new(33)));
        let mut targets = Vec::new();
        for _ in 0..2 {
            gic.emulate_gicd_write_with_targets(gicd::IPRIORITYR + 32, 4, 0xa0a0_10a0, |i| {
                targets.push(i)
            });
        }
        assert_eq!(targets, [1]);
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(33));
        assert_eq!(hw.lrs[0].priority, 0x10);
        assert!(gic.is_pending(cpu, IrqId::new(23)));
        assert!(gic.is_pending(VcpuId::BSP, IrqId::new(32)));
    }

    #[test]
    fn pending_lrs_compete_with_new_irqs_even_with_one_free_slot() {
        let mut gic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(3);
        let cpu = VcpuId::BSP;
        gic.emulate_gicd_write(gicd::CTLR, 4, 2);
        gic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 0x0f);
        gic.emulate_gicd_write(gicd::IPRIORITYR + 32, 4, 0x2010_f0e0);
        gic.emulate_gicd_write(gicd::ISPENDR + 4, 4, 0x03);
        gic.sync_to_lrs(cpu, &mut hw);
        gic.emulate_gicd_write(gicd::ISPENDR + 4, 4, 0x0c);
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(32));
        assert_eq!(hw.lrs[1].vintid, IrqId::new(35));
        assert_eq!(hw.lrs[2].vintid, IrqId::new(34));
        assert!(gic.is_pending(cpu, IrqId::new(33)));
        assert_ne!(hw.hcr & ich_hcr_el2::UIE, 0);
        assert_eq!(gic.emulate_gicd_read(gicd::ISPENDR + 4, 4), 0xf);
    }

    #[test]
    fn cancellation_releases_only_real_hardware_acknowledgements_once() {
        let cpu = VcpuId::BSP;
        for mask_first in [false, true] {
            for id in [27, 35] {
                let mut gic = VirtualGicV3::new(1, 64);
                let mut hw = MockLrs::new(1);
                let irq = IrqId::new(id);
                let physical = IrqId::new(if id == 27 { 27 } else { 99 });
                let write = |gic: &mut VirtualGicV3, reg| {
                    let mask = 1 << (id % 32);
                    if id < 32 {
                        gic.emulate_gicr_write(cpu, gicr::SGI_BASE + reg, mask);
                    } else {
                        gic.emulate_gicd_write(reg + 4, 4, mask);
                    }
                };
                gic.emulate_gicd_write(gicd::CTLR, 4, 2);
                write(&mut gic, gicd::ISENABLER);
                assert!(gic.inject_irq(cpu, irq, Some(physical)));
                gic.sync_to_lrs(cpu, &mut hw);
                assert_eq!(hw.lrs[0].pintid, Some(physical));
                if mask_first {
                    write(&mut gic, gicd::ICENABLER);
                    gic.sync_to_lrs(cpu, &mut hw);
                    assert!(gic.is_pending(cpu, irq));
                    assert!(hw.deactivated.is_empty());
                }
                write(&mut gic, gicd::ICPENDR);
                write(&mut gic, gicd::ICPENDR);
                gic.sync_to_lrs(cpu, &mut hw);
                assert_eq!(hw.lrs[0], ListRegister::EMPTY);
                assert_eq!(hw.deactivated, [physical]);
                // A software write after a real timer cannot delegate EOI
                // to a physical IRQ which has not been acknowledged.
                write(&mut gic, gicd::ISENABLER);
                write(&mut gic, gicd::ISPENDR);
                gic.sync_to_lrs(cpu, &mut hw);
                assert_eq!(hw.lrs[0].vintid, irq);
                assert_eq!(hw.lrs[0].pintid, None);
                write(&mut gic, gicd::ICPENDR);
                gic.sync_to_lrs(cpu, &mut hw);
                assert_eq!(hw.deactivated, [physical]);
            }
        }
    }

    #[test]
    fn physical_arrival_coalesces_before_ack_but_survives_during_service() {
        for active in [false, true] {
            for id in [27, 33] {
                let mut gic = VirtualGicV3::new(2, 64);
                let mut hw = MockLrs::new(2);
                let owner = VcpuId::new(1);
                let irq = IrqId::new(id);
                let bit = 1 << (id % 32);
                let source = if id == 27 {
                    gic.emulate_gicr_write(owner, gicr::ISENABLER0, bit);
                    gic.emulate_gicr_write(owner, gicr::ISPENDR0, bit);
                    owner
                } else {
                    gic.emulate_gicd_write(gicd::CTLR, 4, 2);
                    gic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, 1);
                    gic.emulate_gicd_write(gicd::ISENABLER + 4, 4, bit);
                    gic.emulate_gicd_write(gicd::ISPENDR + 4, 4, bit);
                    VcpuId::BSP
                };
                gic.sync_to_lrs(owner, &mut hw);
                assert_eq!(hw.lrs[0].vintid, irq);
                assert_eq!(hw.lrs[0].pintid, None);
                if active {
                    hw.lrs[0].state = LrState::Active;
                }
                // The SPI arrives on another CPU before this owner's next exit.
                gic.inject_irq(source, irq, Some(irq));
                assert_eq!(gic.take_deferred_kicks(), if id == 33 { 2 } else { 0 });
                gic.sync_from_lrs(owner, &mut hw);
                gic.sync_to_lrs(owner, &mut hw);
                if active {
                    assert_eq!(hw.lrs[0].state, LrState::Active);
                    assert_eq!(hw.lrs[0].pintid, None);
                    hw.eisr = 1;
                    gic.handle_maintenance_irq(owner, &mut hw);
                    hw.eisr = 0;
                }
                assert_eq!(hw.lrs[0].state, LrState::Pending);
                assert_eq!(hw.lrs[0].pintid, Some(irq));
                assert_eq!(hw.lrs[1], ListRegister::EMPTY);
                hw.lrs[0] = ListRegister::EMPTY;
                gic.sync_from_lrs(owner, &mut hw);
                gic.sync_to_lrs(owner, &mut hw);
                assert_eq!(hw.lrs[0], ListRegister::EMPTY);
                assert!(hw.deactivated.is_empty());
            }
        }
    }

    #[test]
    fn deassertion_preserves_only_the_software_pending_spi() {
        let mut gic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(1);
        let cpu = VcpuId::BSP;
        let uart = IrqId::new(33);
        gic.emulate_gicd_write(gicd::CTLR, 4, 2);
        gic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 2);
        // An explicit write survives both before and after LR installation.
        gic.emulate_gicd_write(gicd::ISPENDR + 4, 4, 2);
        gic.deassert_spi(uart);
        gic.sync_to_lrs(cpu, &mut hw);
        gic.inject_irq(cpu, uart, None);
        gic.deassert_spi(uart);
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0].vintid, uart);
        assert!(!gic.is_pending(cpu, uart));
        // A temporary mask puts the latch back in the software queue.
        gic.emulate_gicd_write(gicd::ICENABLER + 4, 4, 2);
        gic.sync_to_lrs(cpu, &mut hw);
        gic.deassert_spi(uart);
        assert!(gic.is_pending(cpu, uart));
        gic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 2);
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0].vintid, uart);
        hw.eisr = 1;
        gic.handle_maintenance_irq(cpu, &mut hw);
        hw.eisr = 0;
        // No stale latch can keep a later level-only occurrence alive.
        gic.inject_irq(cpu, uart, None);
        gic.sync_to_lrs(cpu, &mut hw);
        gic.deassert_spi(uart);
        gic.sync_to_lrs(cpu, &mut hw);
        assert_eq!(hw.lrs[0], ListRegister::EMPTY);
    }

    #[test]
    fn guest_active_blocks_pending_and_resident_irqs_until_clear() {
        let owner = VcpuId::new(1);
        for resident in [false, true] {
            for id in [27, 35] {
                let mut gic = VirtualGicV3::new(2, 64);
                let mut hw = MockLrs::new(2);
                let irq = IrqId::new(id);
                let bit = 1 << (id % 32);
                let write = |gic: &mut VirtualGicV3, reg| {
                    if id < 32 {
                        return gic.emulate_gicr_write_and_notify(
                            owner,
                            gicr::SGI_BASE + reg,
                            4,
                            bit,
                        );
                    }
                    let mut targets = Vec::new();
                    gic.emulate_gicd_write_with_targets(reg + 4, 4, bit, |i| targets.push(i));
                    assert!(targets.is_empty() || targets == [owner.as_usize()]);
                    !targets.is_empty()
                };
                gic.emulate_gicd_write(gicd::CTLR, 4, 2);
                gic.emulate_gicd_write(gicd::IROUTER + 35 * 8, 8, 1);
                write(&mut gic, gicd::ISENABLER);
                if resident {
                    assert!(write(&mut gic, gicd::ISPENDR));
                    gic.sync_to_lrs(owner, &mut hw);
                    assert_eq!(hw.lrs[0].state, LrState::Pending);
                    assert!(write(&mut gic, gicd::ISACTIVER));
                } else {
                    write(&mut gic, gicd::ISACTIVER);
                    assert!(!write(&mut gic, gicd::ISPENDR));
                }

                gic.sync_from_lrs(owner, &mut hw);
                gic.sync_to_lrs(owner, &mut hw);
                assert_eq!(hw.lrs[0], ListRegister::EMPTY);
                assert!(gic.is_pending(owner, irq));
                assert_eq!(gic.direct_ppi_lr(owner, irq), None);
                assert!(write(&mut gic, gicd::ICACTIVER));
                gic.sync_to_lrs(owner, &mut hw);
                assert_eq!(hw.lrs[0].vintid, irq);
                assert_eq!(hw.lrs[0].state, LrState::Pending);
                assert!(!gic.is_pending(owner, irq));
            }
        }
    }

    #[test]
    fn hardware_repend_drops_physical_ack_once_at_deactivation() {
        let cpu = VcpuId::BSP;
        let timer = IrqId::new(27);
        let bit = 1 << 27;
        for cancel in [false, true] {
            for explicit_clear in [false, true] {
                let mut gic = VirtualGicV3::new(1, 64);
                let mut hw = MockLrs::new(2);
                gic.emulate_gicr_write(cpu, gicr::ISENABLER0, bit);
                gic.inject_irq(cpu, timer, Some(timer));
                gic.sync_to_lrs(cpu, &mut hw);
                hw.lrs[0].state = LrState::Active;
                gic.sync_from_lrs(cpu, &mut hw);
                gic.emulate_gicr_write(cpu, gicr::ISPENDR0, bit);
                gic.sync_to_lrs(cpu, &mut hw);
                assert_eq!(hw.lrs[0].state, LrState::Active);
                assert_eq!(hw.lrs[0].pintid, None);
                assert!(hw.lrs[0].eoi_maintenance);
                assert_eq!(hw.lrs[1], ListRegister::EMPTY);
                if cancel {
                    gic.emulate_gicr_write(cpu, gicr::ICPENDR0, bit);
                    gic.sync_to_lrs(cpu, &mut hw);
                }
                assert_eq!(gic.emulate_gicr_read(cpu, gicr::ISACTIVER0), bit);
                assert!(hw.deactivated.is_empty());
                if explicit_clear {
                    gic.emulate_gicr_write(cpu, gicr::ICACTIVER0, bit);
                    gic.sync_to_lrs(cpu, &mut hw);
                } else {
                    hw.eisr = 1;
                    gic.handle_maintenance_irq(cpu, &mut hw);
                    hw.eisr = 0;
                }
                assert_eq!(gic.emulate_gicr_read(cpu, gicr::ISACTIVER0), 0);
                if !cancel {
                    assert_eq!(hw.lrs[0].vintid, timer);
                    assert_eq!(hw.lrs[0].pintid, None);
                    assert_eq!(hw.lrs[0].state, LrState::Pending);
                    hw.eisr = 1;
                    gic.handle_maintenance_irq(cpu, &mut hw);
                    hw.eisr = 0;
                }
                gic.sync_from_lrs(cpu, &mut hw);
                gic.sync_to_lrs(cpu, &mut hw);
                assert_eq!(hw.lrs[0], ListRegister::EMPTY);
                assert_eq!(hw.deactivated, [timer]);
            }
        }
    }

    #[test]
    fn re_pended_spi_follows_new_route_after_hardware_eoi() {
        let mut gic = VirtualGicV3::new(2, 64);
        let mut hw = MockLrs::new(1);
        let mut remote = MockLrs::new(1);
        let cpu = VcpuId::BSP;
        let irq = IrqId::new(33);
        let physical = IrqId::new(99);
        gic.emulate_gicd_write(gicd::CTLR, 4, 2);
        gic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 2);
        gic.inject_irq(cpu, irq, Some(physical));
        gic.sync_to_lrs(cpu, &mut hw);
        hw.lrs[0].state = LrState::Active;
        gic.sync_from_lrs(cpu, &mut hw);
        gic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, 1);
        let mut targets = Vec::new();
        gic.emulate_gicd_write_with_targets(gicd::ISPENDR + 4, 4, 2, |i| targets.push(i));
        assert_eq!(targets, [0]);
        gic.sync_to_lrs(cpu, &mut hw);
        assert!(hw.lrs[0].eoi_maintenance);
        gic.sync_to_lrs(VcpuId::new(1), &mut remote);
        assert_eq!(remote.lrs[0], ListRegister::EMPTY);
        hw.eisr = 1;
        gic.handle_maintenance_irq(cpu, &mut hw);
        assert_eq!(hw.deactivated, [physical]);
        assert_eq!(gic.take_deferred_kicks(), 1 << 1);
        gic.sync_to_lrs(VcpuId::new(1), &mut remote);
        assert_eq!(remote.lrs[0].vintid, irq);
        assert_eq!(remote.lrs[0].pintid, None);
    }

    #[test]
    fn cpu_off_preserves_software_repend_without_reusing_old_timer_ack() {
        let mut gic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(1);
        let cpu = VcpuId::BSP;
        let timer = IrqId::new(27);
        gic.emulate_gicr_write(cpu, gicr::ISENABLER0, 1 << 27);
        gic.inject_irq(cpu, timer, Some(timer));
        gic.sync_to_lrs(cpu, &mut hw);
        hw.lrs[0].state = LrState::Active;
        gic.sync_from_lrs(cpu, &mut hw);
        gic.emulate_gicr_write(cpu, gicr::ISPENDR0, 1 << 27);
        gic.sync_to_lrs(cpu, &mut hw);
        gic.retire_lrs(cpu);
        // CPU_OFF quiesces the physical timer and resets the interface.
        let mut restarted = MockLrs::new(1);
        gic.sync_to_lrs(cpu, &mut restarted);
        assert_eq!(restarted.lrs[0].vintid, timer);
        assert_eq!(restarted.lrs[0].pintid, None);
        restarted.eisr = 1;
        gic.handle_maintenance_irq(cpu, &mut restarted);
        assert_eq!(restarted.lrs[0], ListRegister::EMPTY);
        assert!(restarted.deactivated.is_empty());
    }

    #[test]
    fn hardware_eoi_without_maintenance_retires_the_active_shadow() {
        let mut gic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(2);
        let cpu = VcpuId::BSP;
        let timer = IrqId::new(27);
        gic.emulate_gicr_write(cpu, gicr::ISENABLER0, 1 << 27);
        gic.inject_irq(cpu, timer, Some(timer));
        gic.sync_to_lrs(cpu, &mut hw);
        hw.lrs[0].state = LrState::Active;
        gic.sync_from_lrs(cpu, &mut hw);
        assert_eq!(gic.emulate_gicr_read(cpu, gicr::ISACTIVER0), 1 << 27);
        hw.lrs[0] = ListRegister::EMPTY;
        gic.sync_from_lrs(cpu, &mut hw);
        assert_eq!(gic.emulate_gicr_read(cpu, gicr::ISACTIVER0), 0);
        assert!(hw.deactivated.is_empty());
    }

    #[test]
    fn single_spi_skips_remote_lr_bank_and_preserves_disabled_pending() {
        let mut vgic = VirtualGicV3::new(2, 96);
        let mut hw = MockLrs::new(4);
        let local = VcpuId::BSP;
        let remote = VcpuId::new(1);
        vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
        vgic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, 1);
        vgic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 1 << 1);
        vgic.emulate_gicd_write(gicd::ISPENDR + 4, 4, (1 << 1) | (1 << 2));
        hw.hcr = ich_hcr_el2::EN | ich_hcr_el2::UIE;
        hw.lrs[2] = ListRegister {
            vintid: IrqId::new(5),
            state: LrState::Active,
            ..ListRegister::EMPTY
        };

        vgic.sync_to_lrs(local, &mut hw);
        assert_eq!(hw.elrsr_reads.get(), 0);
        assert_eq!(hw.hcr, ich_hcr_el2::EN);
        assert!(vgic.is_pending(remote, IrqId::new(33)));

        // Rerouting a pending SPI takes effect immediately, even with a busy LR.
        vgic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, 0);
        vgic.sync_to_lrs(local, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(33));
        assert_eq!(hw.lrs[2].state, LrState::Active);
        assert!(vgic.is_pending(local, IrqId::new(34)));
        vgic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 1 << 2);
        vgic.sync_to_lrs(local, &mut hw);
        assert_eq!(hw.lrs[1].vintid, IrqId::new(34));
    }

    #[test]
    fn single_private_irq_checks_all_occupied_slots_before_refill() {
        let mut vgic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(4);
        let irq = IrqId::new(5);
        hw.lrs[3] = ListRegister {
            vintid: irq,
            state: LrState::PendingAndActive,
            ..ListRegister::EMPTY
        };
        vgic.inject_irq(VcpuId::BSP, irq, None);
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0], ListRegister::EMPTY);
        assert!(vgic.is_pending(VcpuId::BSP, irq));
        hw.eisr = 1 << 3;
        vgic.handle_maintenance_irq(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].vintid, irq);
        assert!(!vgic.is_pending(VcpuId::BSP, irq));
    }

    #[test]
    fn vgic_spi_routing_priority_and_maintenance_refill() {
        let mut vgic = VirtualGicV3::new(2, 128);
        let mut hw = MockLrs::new(2); // Only 2 LRs to test overflow & refill!

        // Guest enables GICD Group1NS, enables SPI 33, 34, 35, routes all to vCPU 1
        vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
        vgic.emulate_gicd_write(gicd::ISENABLER + 4, 4, (1 << 1) | (1 << 2) | (1 << 3)); // 33, 34, 35
        for intid in 33..=35 {
            vgic.emulate_gicd_write(gicd::IROUTER + intid * 8, 8, 1); // Aff0 = 1 -> vCPU 1
        }
        // Set priorities: IRQ 35 = 0x20 (highest), IRQ 33 = 0x50, IRQ 34 = 0x90
        vgic.spi_priority[35] = 0x20;
        vgic.spi_priority[33] = 0x50;
        vgic.spi_priority[34] = 0x90;

        // Bind passthrough HW IRQ 99 to virtual IRQ 33
        assert!(vgic.map_hw_irq(VcpuId::new(1), IrqId::new(33), IrqId::new(99)));

        // Inject all 3 SPIs
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(33), None));
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(34), None));
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(35), None));

        // Sync to vCPU 0 -> gets nothing because routed to vCPU 1!
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].state, LrState::Invalid);

        // Sync to vCPU 1 -> loads IRQ 35 (0x20) and IRQ 33 (0x50, HW=99), sets UIE due to IRQ 34 spill!
        vgic.sync_to_lrs(VcpuId::new(1), &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(35));
        assert_eq!(hw.lrs[0].state, LrState::Pending);
        assert!(hw.lrs[0].eoi_maintenance);
        assert_eq!(hw.lrs[1].vintid, IrqId::new(33));
        assert_eq!(hw.lrs[1].pintid, Some(IrqId::new(99)));
        assert!(!hw.lrs[1].eoi_maintenance);
        assert_ne!(hw.hcr & ich_hcr_el2::UIE, 0);

        // Guest EOIs LR 0 -> maintenance interrupt fires with EISR bit 0 set
        hw.eisr = 1 << 0;
        vgic.handle_maintenance_irq(VcpuId::new(1), &mut hw);
        hw.eisr = 0;
        assert_eq!(hw.lrs[0].vintid, IrqId::new(34));
        assert_eq!(hw.lrs[0].state, LrState::Pending);
        assert_eq!(hw.hcr & ich_hcr_el2::UIE, 0); // No more overflow!
    }

    #[cfg(feature = "rk3588")]
    #[test]
    fn rk3588_can1_physical_spi_reaches_guest_list_register() {
        let irq = IrqId::new(374);
        let mut vgic = VirtualGicV3::new(1, 512);
        let mut hw = MockLrs::new(1);
        vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
        vgic.emulate_gicd_write(gicd::ISENABLER + (374 / 32) * 4, 4, 1 << (374 % 32));
        assert!(vgic.map_hw_irq(VcpuId::BSP, irq, irq));
        assert!(vgic.inject_irq(VcpuId::BSP, irq, None));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].vintid, irq);
        assert_eq!(hw.lrs[0].pintid, Some(irq));
    }

    #[test]
    fn vgic_sgi_and_gicr_ppi_emulation() {
        let mut vgic = VirtualGicV3::new(4, 96);
        let mut hw = MockLrs::new(4);

        // Enable PPI 27 (virtual timer) on vCPU 2 via GICR_ISENABLER0
        vgic.emulate_gicr_write(VcpuId::new(2), gicr::ISENABLER0, 1 << 27);
        assert!(vgic.is_enabled(VcpuId::new(2), IrqId::new(27)));

        // vCPU 0 sends SGI #5 to vCPU 2 and 3
        vgic.inject_sgi(
            VcpuId::BSP,
            Sgi1rValue {
                target_list: (1 << 2) | (1 << 3),
                aff1: 0,
                intid: IrqId::new(5),
                aff2: 0,
                irm_broadcast: false,
                aff3: 0,
            },
        );
        assert!(vgic.is_pending(VcpuId::new(2), IrqId::new(5)));
        assert!(vgic.is_pending(VcpuId::new(3), IrqId::new(5)));
        assert!(!vgic.is_pending(VcpuId::BSP, IrqId::new(5)));

        vgic.sync_to_lrs(VcpuId::new(2), &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(5));
        assert_eq!(hw.lrs[0].state, LrState::Pending);
    }

    #[test]
    fn vgic_sgi_affinity_filtering_and_broadcast() {
        let mut vgic = VirtualGicV3::new(4, 64);

        // Targeted SGI to non-existent cluster Aff1=1 must NOT misdeliver to cluster 0 vCPU 0
        vgic.inject_sgi(
            VcpuId::BSP,
            Sgi1rValue {
                target_list: 0b0001,
                aff1: 1,
                intid: IrqId::new(2),
                aff2: 0,
                irm_broadcast: false,
                aff3: 0,
            },
        );
        for cpu in 0..4u16 {
            assert!(!vgic.is_pending(VcpuId::new(cpu), IrqId::new(2)));
        }

        // Broadcast (IRM=1) ignores Aff1/2/3 and delivers to every vCPU except sender (vCPU 1)
        vgic.inject_sgi(
            VcpuId::new(1),
            Sgi1rValue {
                target_list: 0,
                aff1: 5,
                intid: IrqId::new(4),
                aff2: 0,
                irm_broadcast: true,
                aff3: 0,
            },
        );
        assert!(vgic.is_pending(VcpuId::new(0), IrqId::new(4)));
        assert!(!vgic.is_pending(VcpuId::new(1), IrqId::new(4)));
        assert!(vgic.is_pending(VcpuId::new(2), IrqId::new(4)));
        assert!(vgic.is_pending(VcpuId::new(3), IrqId::new(4)));
    }

    #[test]
    fn vgic_sync_from_lrs_no_phantom_duplicate_and_preserves_new_pending() {
        let mut vgic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(2);
        vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
        vgic.emulate_gicd_write(gicd::ISENABLER + 4, 4, 1 << 3); // SPI 35

        // 1) No phantom duplicate: exit while LR is still Pending, then EOI later
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(35), None));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(35));
        assert_eq!(hw.lrs[0].state, LrState::Pending);
        assert!(!vgic.is_pending(VcpuId::BSP, IrqId::new(35)));

        // Guest exits on unrelated trap before acking IRQ 35
        vgic.sync_from_lrs(VcpuId::BSP, &mut hw);
        assert!(!vgic.is_pending(VcpuId::BSP, IrqId::new(35)));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[1].state, LrState::Invalid);

        // Guest acks and EOIs IRQ 35 -> must NOT re-inject a phantom second IRQ 35!
        hw.eisr = 1 << 0;
        vgic.handle_maintenance_irq(VcpuId::BSP, &mut hw);
        hw.eisr = 0;
        assert_eq!(hw.lrs[0].state, LrState::Invalid);
        assert!(!vgic.is_pending(VcpuId::BSP, IrqId::new(35)));

        // 2) New edge arrives while LR is Active -> sync_from_lrs must preserve pending bit!
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(35), None));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        hw.lrs[0].state = LrState::Active;
        // Second edge arrives while first is Active
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(35), None));
        vgic.sync_from_lrs(VcpuId::BSP, &mut hw);
        assert!(vgic.is_pending(VcpuId::BSP, IrqId::new(35)));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[1], ListRegister::EMPTY);
        assert!(vgic.is_pending(VcpuId::BSP, IrqId::new(35)));

        // Guest EOIs first occurrence -> maintenance refill loads second occurrence!
        hw.eisr = 1 << 0;
        vgic.handle_maintenance_irq(VcpuId::BSP, &mut hw);
        hw.eisr = 0;
        assert_eq!(hw.lrs[0].vintid, IrqId::new(35));
        assert_eq!(hw.lrs[0].state, LrState::Pending);
    }

    #[test]
    fn vgic_priority_eviction_and_active_protection() {
        let mut vgic = VirtualGicV3::new(1, 64);
        let mut hw = MockLrs::new(2);
        vgic.emulate_gicd_write(gicd::CTLR, 4, gicd::CTLR_ENABLE_GRP1_NS as u64);
        vgic.emulate_gicd_write(
            gicd::ISENABLER + 4,
            4,
            (1 << 1) | (1 << 2) | (1 << 3) | (1 << 4),
        );
        vgic.emulate_gicd_write(gicd::IPRIORITYR + 33, 1, 0x80);
        vgic.emulate_gicd_write(gicd::IPRIORITYR + 34, 1, 0x90);
        vgic.emulate_gicd_write(gicd::IPRIORITYR + 35, 1, 0x10); // high-priority RT IRQ
        vgic.emulate_gicd_write(gicd::IPRIORITYR + 36, 1, 0x05); // ultra-high priority IRQ

        // Fill both LRs with lower-priority Pending IRQs 33 (0x80) and 34 (0x90)
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(33), None));
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(34), None));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(33));
        assert_eq!(hw.lrs[1].vintid, IrqId::new(34));

        // Urgent IRQ 35 (0x10) arrives -> evicts Pending IRQ 34 (0x90) back to pending bitmap!
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(35), None));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(33));
        assert_eq!(hw.lrs[1].vintid, IrqId::new(35));
        assert!(vgic.is_pending(VcpuId::BSP, IrqId::new(34)));
        assert_ne!(hw.hcr & ich_hcr_el2::UIE, 0);

        // Once both LRs are Active, even higher-priority IRQ 36 must NOT evict an Active LR!
        hw.lrs[0].state = LrState::Active;
        hw.lrs[1].state = LrState::Active;
        assert!(vgic.inject_irq(VcpuId::BSP, IrqId::new(36), None));
        vgic.sync_to_lrs(VcpuId::BSP, &mut hw);
        assert_eq!(hw.lrs[0].vintid, IrqId::new(33));
        assert_eq!(hw.lrs[1].vintid, IrqId::new(35));
        assert!(vgic.is_pending(VcpuId::BSP, IrqId::new(36)));
        assert_ne!(hw.hcr & ich_hcr_el2::UIE, 0);
    }

    #[test]
    fn vgic_gicd_irouter_and_ipriorityr_bounds_and_width() {
        let mut vgic = VirtualGicV3::new(2, 64);

        // Byte writes to GICD_IPRIORITYR must not clobber adjacent IRQs
        vgic.emulate_gicd_write(gicd::IPRIORITYR + 33, 1, 0x20);
        assert_eq!(vgic.emulate_gicd_read(gicd::IPRIORITYR + 32, 1), 0xA0);
        assert_eq!(vgic.emulate_gicd_read(gicd::IPRIORITYR + 33, 1), 0x20);
        assert_eq!(vgic.emulate_gicd_read(gicd::IPRIORITYR + 34, 1), 0xA0);

        // Out-of-range SPI (>= num_irqs = 64) reads 0 and ignores writes
        vgic.emulate_gicd_write(gicd::IPRIORITYR + 96, 1, 0x10);
        assert_eq!(vgic.emulate_gicd_read(gicd::IPRIORITYR + 96, 1), 0);

        // 32-bit low/high halves of GICD_IROUTER33
        vgic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 4, 1);
        vgic.emulate_gicd_write(gicd::IROUTER + 33 * 8 + 4, 4, 0);
        assert_eq!(vgic.emulate_gicd_read(gicd::IROUTER + 33 * 8, 8), 1);
        assert_eq!(vgic.spi_target[33], VcpuId::new(1));

        // Non-zero upper affinity (Aff1=1) falls back cleanly to BSP (0)
        vgic.emulate_gicd_write(gicd::IROUTER + 33 * 8, 8, (1u64 << 8) | 1);
        assert_eq!(vgic.spi_target[33], VcpuId::BSP);

        // Out-of-bounds IROUTER (>= num_irqs) returns 0
        vgic.emulate_gicd_write(gicd::IROUTER + 64 * 8, 8, 1);
        assert_eq!(vgic.emulate_gicd_read(gicd::IROUTER + 64 * 8, 8), 0);
    }

    #[test]
    fn vgic_linux_pidr2_gicr_typer_and_sized_priority() {
        let mut vgic = VirtualGicV3::new(2, 64);

        // Linux irq-gic-v3 checks ((PIDR2 >> 4) & 0xF) == 3 on both GICD and GICR
        assert_eq!(vgic.emulate_gicd_read(gicd::PIDR2, 4), 0x30);
        assert_eq!(
            vgic.emulate_gicr_read_sized(VcpuId::BSP, gicr::PIDR2, 4),
            0x30
        );

        // 64-bit and 32-bit low/high reads of GICR_TYPER on vCPU 0 (non-last) and vCPU 1 (last)
        assert_eq!(vgic.emulate_gicr_read_sized(VcpuId::BSP, gicr::TYPER, 8), 0);
        let typer1_64 = vgic.emulate_gicr_read_sized(VcpuId::new(1), gicr::TYPER, 8);
        assert_eq!(typer1_64, (1u64 << 32) | (1u64 << 8) | gicr::TYPER_LAST);
        assert_eq!(
            vgic.emulate_gicr_read_sized(VcpuId::new(1), gicr::TYPER, 4),
            (1u64 << 8) | gicr::TYPER_LAST
        );
        assert_eq!(
            vgic.emulate_gicr_read_sized(VcpuId::new(1), gicr::TYPER + 4, 4),
            1
        );

        // 1-byte and 4-byte writes to GICR_IPRIORITYR0 (PPI 27 priority at offset 27)
        vgic.emulate_gicr_write_sized(VcpuId::new(1), gicr::IPRIORITYR0 + 27, 1, 0x40);
        assert_eq!(
            vgic.emulate_gicr_read_sized(VcpuId::new(1), gicr::IPRIORITYR0 + 27, 1),
            0x40
        );
        assert_eq!(
            vgic.emulate_gicr_read_sized(VcpuId::new(1), gicr::IPRIORITYR0 + 26, 1),
            0xA0
        );
    }
}
