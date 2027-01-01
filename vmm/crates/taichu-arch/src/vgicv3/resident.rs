// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial

//! A pending LR is still visible to the guest distributor. Only its owner
//! may modify the hardware slot. Keep a shadow under the VM lock so other
//! CPUs can request a withdrawal and wake the owner without scanning INTIDs.

use super::{
    GicV3HwLrs, IrqId, ListRegister, LrState, VcpuId, VgicVcpuState, VirtualGicV3, NUM_PRIVATE_IRQS,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LrChange {
    Refresh,
    Repend,
    Cancel,
    SetActive,
    ClearActive,
}

impl VgicVcpuState {
    #[inline]
    pub(super) fn ready_private(&self) -> u32 {
        self.enabled & self.pending & !self.active
    }

    /// Visit LRs that intersect one 32-bit distributor/redistributor word.
    fn matching_slots(&self, word: usize, mask: u32, change: LrChange) -> (u16, u32) {
        let mut slots = 0;
        let mut pending = 0;
        let mut live = self.live_lrs;
        while live != 0 {
            let i = live.trailing_zeros() as usize;
            live &= live - 1;
            let lr = self.saved_lrs[i];
            let id = lr.vintid.as_usize();
            let bit = 1 << (id % 32);
            if id / 32 != word || mask & bit == 0 {
                continue;
            }
            if self.cancel_lrs & (1 << i) == 0
                && matches!(lr.state, LrState::Pending | LrState::PendingAndActive)
            {
                slots |= 1 << i;
                pending |= bit;
            } else if matches!(change, LrChange::SetActive | LrChange::ClearActive)
                || (change == LrChange::Repend && lr.pintid.is_some())
            {
                slots |= 1 << i;
            }
        }
        (slots, pending)
    }

    pub(super) fn listed_pending(&self, word: usize) -> u32 {
        self.matching_slots(word, u32::MAX, LrChange::Refresh).1
    }

    pub(super) fn invalidate_lrs(&mut self, word: usize, bits: u32, change: LrChange) -> bool {
        let (slots, _) = self.matching_slots(word, bits, change);
        self.dirty_lrs |= slots;
        if change == LrChange::ClearActive {
            self.deactivate_lrs |= slots;
        } else if change == LrChange::SetActive {
            self.deactivate_lrs &= !slots;
        } else if change == LrChange::Cancel {
            self.cancel_lrs |= slots;
            let held = self.queued_hw[word] & bits;
            if held != 0 {
                self.queued_hw[word] &= !held;
                self.release_hw[word] |= held;
                self.release_words |= 1 << word;
                return true;
            }
        }
        slots != 0
    }
}

impl VirtualGicV3 {
    pub(super) fn pending_spis(&self, word: usize) -> u32 {
        let mut pending = self.spi_pending[word];
        if self.listed_spis[word] != 0 {
            for cpu in &self.vcpus {
                pending |= cpu.listed_pending(word);
            }
        }
        pending
    }

    pub(super) fn invalidate_spis(
        &mut self,
        word: usize,
        bits: u32,
        change: LrChange,
        mut on_target: impl FnMut(usize),
    ) {
        if self.listed_spis[word] & bits == 0
            && (change != LrChange::Cancel || self.mapped_spis[word] & bits == 0)
        {
            return;
        }
        for index in 0..self.vcpus.len() {
            if self.vcpus[index].invalidate_lrs(word, bits, change) {
                self.schedule_refresh(index);
                on_target(index);
            }
        }
    }

    pub(super) fn schedule_refresh(&mut self, cpu: usize) {
        if cpu < 64 {
            self.refresh_mask |= 1 << cpu;
        }
    }

    /// Only a physical acknowledgement can back a hardware LR.
    /// A guest ISPENDR write by itself creates a software LR.
    #[inline]
    pub(super) fn take_spi_hw(&mut self, id: usize) -> Option<IrqId> {
        let hw = self.spi_hw_irq[id]?;
        let bit = 1 << (id % 32);
        for state in &mut self.vcpus {
            if state.queued_hw[id / 32] & bit != 0 {
                state.queued_hw[id / 32] &= !bit;
                return Some(hw);
            }
        }
        None
    }

    pub(super) fn requeue_lr(&mut self, cpu: VcpuId, slot: usize, irq: IrqId) {
        let state = &mut self.vcpus[cpu.as_usize()];
        let id = irq.as_usize();
        if state.saved_lrs[slot].pintid.is_some() {
            state.queued_hw[id / 32] |= 1 << (id % 32);
        }
        if id >= NUM_PRIVATE_IRQS {
            self.latched_spis[id / 32] |= self.listed_latches[id / 32] & (1 << (id % 32));
        }
        self.set_pending_state(cpu, irq, true);
    }

    /// Move an ISPENDR latch with its occurrence on installation or coalescing.
    #[inline]
    pub(super) fn list_spi_latch(&mut self, id: usize) {
        let word = id / 32;
        let bit = 1 << (id % 32);
        self.listed_latches[word] |= self.latched_spis[word] & bit;
        self.latched_spis[word] &= !bit;
    }

    /// Called for an LR actually installed by this vGIC. An SPI remains
    /// pinned here even if the route changes before the owner takes a trap.
    #[inline]
    pub(super) fn install_lr<L: GicV3HwLrs>(
        &mut self,
        cpu: usize,
        slot: usize,
        lr: ListRegister,
        hw: &mut L,
    ) {
        let state = &mut self.vcpus[cpu];
        state.saved_lrs[slot] = lr;
        state.live_lrs |= 1 << slot;
        let id = lr.vintid.as_usize();
        if id >= NUM_PRIVATE_IRQS {
            self.listed_spis[id / 32] |= 1 << (id % 32);
            self.list_spi_latch(id);
        }
        hw.write_lr(slot, lr);
    }

    /// Unlink a retired LR, making a queued second occurrence eligible again.
    /// Notify the new target *after* removal, otherwise it can miss the handoff.
    #[inline(always)]
    pub(super) fn unlink_lr(&mut self, cpu: usize, slot: usize) {
        let state = &mut self.vcpus[cpu];
        let bit = 1 << slot;
        if state.live_lrs & bit == 0 {
            return;
        }
        let lr = state.saved_lrs[slot];
        let irq = lr.vintid;
        state.live_lrs &= !bit;
        state.dirty_lrs &= !bit;
        state.cancel_lrs &= !bit;
        state.deactivate_lrs &= !bit;
        state.deferred_dir[slot] = None;
        state.saved_lrs[slot] = ListRegister::EMPTY;
        if matches!(lr.state, LrState::Active | LrState::PendingAndActive) {
            self.set_active(VcpuId::new(cpu as u16), irq, false);
        }
        let id = irq.as_usize();
        if id >= NUM_PRIVATE_IRQS {
            let word = id / 32;
            let mask = 1 << (id % 32);
            self.listed_spis[word] &= !mask;
            self.listed_latches[word] &= !mask;
            if self.spi_pending[word] & mask == 0 {
                return;
            }
            self.update_spi_summary(word);
            let new_cpu = self.spi_target[id].as_usize();
            if new_cpu != cpu && self.spi_delivery_enabled(irq) {
                self.request_kick(new_cpu);
            }
        }
    }

    #[inline]
    pub(super) fn request_kick(&mut self, cpu: usize) {
        if cpu < 64 {
            self.deferred_kicks |= 1 << cpu;
        }
    }

    /// Consume delayed wakeups, indexed by virtual CPU in the platform affinity mask.
    pub fn take_deferred_kicks(&mut self) -> u64 {
        core::mem::take(&mut self.deferred_kicks)
    }

    /// Refill only invalidated slots. A remote guest may have already
    /// acknowledged its IRQ. Only ICACTIVER can withdraw an active occurrence.
    #[inline(never)]
    pub(super) fn refresh_lrs<L: GicV3HwLrs>(&mut self, vcpu: VcpuId, hw: &mut L) {
        let cpu = vcpu.as_usize();
        if cpu < 64 {
            self.refresh_mask &= !(1 << cpu);
        }
        // A masked or spilled HW IRQ is still active at the physical GIC.
        // Canceling it before it gets a new LR removes its guest EOI path.
        let state = &mut self.vcpus[cpu];
        let mut words = core::mem::take(&mut state.release_words);
        while words != 0 {
            let word = words.trailing_zeros() as usize;
            words &= words - 1;
            let mut bits = core::mem::take(&mut state.release_hw[word]);
            while bits != 0 {
                let id = 32 * word + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                if let Some(physical) = if word == 0 {
                    state.hw_irq[id]
                } else {
                    self.spi_hw_irq[id]
                } {
                    hw.deactivate(physical);
                }
            }
        }
        let mut dirty = core::mem::take(&mut self.vcpus[cpu].dirty_lrs);
        let cancel = core::mem::take(&mut self.vcpus[cpu].cancel_lrs);
        let deactivate = core::mem::take(&mut self.vcpus[cpu].deactivate_lrs);
        while dirty != 0 {
            let slot = dirty.trailing_zeros() as usize;
            dirty &= dirty - 1;
            let mut lr = hw.read_lr(slot);
            if lr.vintid != self.vcpus[cpu].saved_lrs[slot].vintid || lr.state == LrState::Invalid {
                continue;
            }
            let canceled = cancel & (1 << slot) != 0;
            if lr.state == LrState::Pending {
                if !canceled {
                    self.requeue_lr(vcpu, slot, lr.vintid);
                }
                hw.write_lr(slot, ListRegister::EMPTY);
                if canceled {
                    if let Some(physical) = lr.pintid {
                        hw.deactivate(physical);
                    }
                }
                self.unlink_lr(cpu, slot);
                continue;
            }

            if lr.state == LrState::PendingAndActive && !canceled {
                self.set_pending_state(vcpu, lr.vintid, true);
            }
            if deactivate & (1 << slot) != 0 {
                hw.write_lr(slot, ListRegister::EMPTY);
                if let Some(physical) = lr.pintid.or(self.vcpus[cpu].deferred_dir[slot]) {
                    hw.deactivate(physical);
                }
                self.unlink_lr(cpu, slot);
                continue;
            }

            // Hardware-backed LRs don't signal EOI maintenance. If software
            // pends the same IRQ during active service, take responsibility
            // for DIR so the guest's EOI also wakes us to refill this INTID.
            lr.state = LrState::Active;
            if lr.pintid.is_some() && self.is_pending(vcpu, lr.vintid) {
                self.vcpus[cpu].deferred_dir[slot] = lr.pintid.take();
                lr.eoi_maintenance = true;
            }
            if self.vcpus[cpu].saved_lrs[slot] != lr {
                self.vcpus[cpu].saved_lrs[slot] = lr;
                hw.write_lr(slot, lr);
            }
        }
    }

    /// Drop the shadow of a departing CPU before its virtual interface is
    /// reset. Preserve unacknowledged software IRQs across CPU_OFF/CPU_ON.
    pub fn retire_lrs(&mut self, vcpu: VcpuId) {
        let cpu = vcpu.as_usize();
        let Some(state) = self.vcpus.get_mut(cpu) else {
            return;
        };
        // The physical CPU teardown quiesces its private timer separately.
        state.pending &= !state.queued_hw[0];
        state.queued_hw[0] = 0;
        state.release_hw[0] = 0;
        state.release_words &= !1;
        let mut live = state.live_lrs;
        self.update_priv_summary(cpu);
        while live != 0 {
            let slot = live.trailing_zeros() as usize;
            live &= live - 1;
            let state = &self.vcpus[cpu];
            let lr = state.saved_lrs[slot];
            if lr.pintid.is_none()
                && state.cancel_lrs & (1 << slot) == 0
                && matches!(lr.state, LrState::Pending | LrState::PendingAndActive)
            {
                self.requeue_lr(vcpu, slot, lr.vintid);
            }
            self.unlink_lr(cpu, slot);
        }
    }
}
