// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Static physical-CPU-pinned, 256-level O(1) preemptive priority scheduler.
//!
//! Matches legacy `CONFIG_MAX_PRIORITY = 256` (`0` = highest real-time priority, `255` = lowest)
//! while eliminating linear runqueue scans and enforcing strict per-VM fault containment.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use taichu_arch::{VcpuId, VmId};
use taichu_config::SchedPolicy;

use crate::vcpu::{FaultReason, VcpuState};

/// Total priority levels supported (0 = highest priority, 255 = reserved IDLE level).
pub const CONFIG_MAX_PRIORITY: usize = 256;
/// Priority level reserved exclusively for the idle context (`255`).
pub const IDLE_PRIORITY: u8 = 255;
/// Maximum priority value permitted for guest vCPUs (`254`, reserving `255` for IDLE).
pub const MAX_GUEST_PRIORITY: u8 = 254;

const FAST_VM_SLOTS: usize = 32;
const FAST_VCPU_SLOTS: usize = 16;
const NONE_IDX: u32 = u32::MAX;

/// Unique key identifying a vCPU inside the scheduler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VcpuKey {
    pub vm_id: VmId,
    pub vcpu_id: VcpuId,
}

impl VcpuKey {
    #[inline]
    pub const fn new(vm_id: VmId, vcpu_id: VcpuId) -> Self {
        Self { vm_id, vcpu_id }
    }
}

/// Errors returned by scheduler registration or state transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedError {
    InvalidPcpu(u32),
    DuplicateVcpu(VcpuKey),
    UnknownVcpu(VcpuKey),
}

impl fmt::Display for SchedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPcpu(cpu) => write!(f, "physical CPU {} out of range", cpu),
            Self::DuplicateVcpu(k) => write!(f, "vCPU {:?} already registered", k),
            Self::UnknownVcpu(k) => write!(f, "vCPU {:?} not registered", k),
        }
    }
}

/// Result of a scheduler timer tick or preemption check on one physical CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedDecision {
    /// Continue executing the current vCPU (or stay idle if `None`).
    KeepRunning(Option<VcpuKey>),
    /// Preempt `from` and switch immediately to `to`.
    Preempt { from: Option<VcpuKey>, to: VcpuKey },
    /// No runnable vCPUs on this pCPU; enter WFI idle.
    Idle,
}

#[derive(Debug, Clone)]
struct SchedEntry {
    key: VcpuKey,
    pcpu_id: u32,
    priority: u8,
    policy: SchedPolicy,
    time_slice_ticks: u32,
    remaining_ticks: u32,
    state: VcpuState,
    in_queue: bool,
    prev_in_q: u32,
    next_in_q: u32,
}

#[derive(Debug, Clone, Copy)]
struct PrioBucket {
    head: u32,
    tail: u32,
}

impl PrioBucket {
    const EMPTY: Self = Self {
        head: NONE_IDX,
        tail: NONE_IDX,
    };
}

#[derive(Debug, Clone)]
struct PerCpuRunQueue {
    /// 256-bit priority bitmap (`4 * 64 = 256`); bit `p` is 1 iff `buckets[p]` is non-empty.
    bitmap: [u64; 4],
    /// Intrusive doubly-linked priority buckets storing direct `u32` indices into `entries`.
    buckets: Vec<PrioBucket>,
    current_idx: Option<usize>,
    current_key: Option<VcpuKey>,
    preempt_count: u64,
}

impl PerCpuRunQueue {
    fn new() -> Self {
        Self {
            bitmap: [0u64; 4],
            buckets: vec![PrioBucket::EMPTY; CONFIG_MAX_PRIORITY],
            current_idx: None,
            current_key: None,
            preempt_count: 0,
        }
    }

    #[inline(always)]
    fn set_bit(&mut self, prio: u8) {
        let p = prio as usize;
        self.bitmap[p >> 6] |= 1u64 << (p & 63);
    }

    #[inline(always)]
    fn clear_bit(&mut self, prio: u8) {
        let p = prio as usize;
        self.bitmap[p >> 6] &= !(1u64 << (p & 63));
    }

    /// O(1) highest-priority (lowest numeric value) lookup across all 256 levels.
    #[inline(always)]
    fn highest_ready_priority(&self) -> Option<u8> {
        let b = &self.bitmap;
        if b[0] != 0 {
            return Some(b[0].trailing_zeros() as u8);
        }
        if b[1] != 0 {
            return Some(64 + b[1].trailing_zeros() as u8);
        }
        if b[2] != 0 {
            return Some(128 + b[2].trailing_zeros() as u8);
        }
        if b[3] != 0 {
            return Some(192 + b[3].trailing_zeros() as u8);
        }
        None
    }

    #[inline(always)]
    fn push_ready_idx(&mut self, entry_idx: usize, entries: &mut [SchedEntry]) {
        if entries[entry_idx].in_queue {
            return;
        }
        let prio = entries[entry_idx].priority;
        let idx_u32 = entry_idx as u32;
        let bucket = &mut self.buckets[prio as usize];
        let old_tail = bucket.tail;

        entries[entry_idx].in_queue = true;
        entries[entry_idx].prev_in_q = old_tail;
        entries[entry_idx].next_in_q = NONE_IDX;

        if old_tail == NONE_IDX {
            bucket.head = idx_u32;
            bucket.tail = idx_u32;
            self.set_bit(prio);
        } else {
            entries[old_tail as usize].next_in_q = idx_u32;
            bucket.tail = idx_u32;
        }
    }

    #[inline(always)]
    fn remove_idx(&mut self, entry_idx: usize, entries: &mut [SchedEntry]) {
        if !entries[entry_idx].in_queue {
            return;
        }
        let prio = entries[entry_idx].priority;
        let prev = entries[entry_idx].prev_in_q;
        let next = entries[entry_idx].next_in_q;

        if prev == NONE_IDX {
            self.buckets[prio as usize].head = next;
        } else {
            entries[prev as usize].next_in_q = next;
        }
        if next == NONE_IDX {
            self.buckets[prio as usize].tail = prev;
        } else {
            entries[next as usize].prev_in_q = prev;
        }
        if self.buckets[prio as usize].head == NONE_IDX {
            self.clear_bit(prio);
        }

        entries[entry_idx].in_queue = false;
        entries[entry_idx].prev_in_q = NONE_IDX;
        entries[entry_idx].next_in_q = NONE_IDX;
    }

    #[inline(always)]
    fn pop_highest_idx(&mut self, entries: &mut [SchedEntry]) -> Option<usize> {
        let prio = self.highest_ready_priority()?;
        let bucket = &mut self.buckets[prio as usize];
        let head = bucket.head;
        if head == NONE_IDX {
            self.clear_bit(prio);
            return None;
        }
        let head_idx = head as usize;
        let next = entries[head_idx].next_in_q;
        bucket.head = next;
        if next == NONE_IDX {
            bucket.tail = NONE_IDX;
            self.clear_bit(prio);
        } else {
            entries[next as usize].prev_in_q = NONE_IDX;
        }
        entries[head_idx].in_queue = false;
        entries[head_idx].prev_in_q = NONE_IDX;
        entries[head_idx].next_in_q = NONE_IDX;
        Some(head_idx)
    }
}

/// Deterministic per-pCPU static-pinned 256-level O(1) preemptive priority scheduler.
#[derive(Debug, Clone)]
pub struct PriorityScheduler {
    pcpu_queues: Vec<PerCpuRunQueue>,
    entries: Vec<SchedEntry>,
    /// O(1) compact direct index table for standard VM/vCPU IDs (`vm < 32, vcpu < 16`).
    fast_index: Vec<[u32; FAST_VCPU_SLOTS]>,
    /// Fallback index map for large VM/vCPU IDs.
    ext_index: BTreeMap<VcpuKey, usize>,
    faulted_vms: Vec<(VmId, FaultReason)>,
}

impl PriorityScheduler {
    /// Creates a new scheduler managing `num_pcpus` physical CPU cores.
    pub fn new(num_pcpus: usize) -> Self {
        let count = num_pcpus.max(1);
        Self {
            pcpu_queues: (0..count).map(|_| PerCpuRunQueue::new()).collect(),
            entries: Vec::new(),
            fast_index: vec![[NONE_IDX; FAST_VCPU_SLOTS]; FAST_VM_SLOTS],
            ext_index: BTreeMap::new(),
            faulted_vms: Vec::new(),
        }
    }

    /// Returns the number of physical CPUs managed by this scheduler.
    #[inline]
    pub fn num_pcpus(&self) -> usize {
        self.pcpu_queues.len()
    }

    #[inline(always)]
    fn lookup_idx(&self, key: VcpuKey) -> Option<usize> {
        let vm = key.vm_id.as_usize();
        let vc = key.vcpu_id.as_usize();
        if vm < FAST_VM_SLOTS && vc < FAST_VCPU_SLOTS {
            let raw = self.fast_index[vm][vc];
            if raw != NONE_IDX {
                Some(raw as usize)
            } else {
                None
            }
        } else {
            self.ext_index.get(&key).copied()
        }
    }

    fn insert_idx(&mut self, key: VcpuKey, idx: usize) {
        let vm = key.vm_id.as_usize();
        let vc = key.vcpu_id.as_usize();
        if vm < FAST_VM_SLOTS && vc < FAST_VCPU_SLOTS && idx < (NONE_IDX as usize) {
            self.fast_index[vm][vc] = idx as u32;
        } else {
            self.ext_index.insert(key, idx);
        }
    }

    /// Registers a vCPU pinned statically to `pcpu_id`.
    ///
    /// Guest priorities are clamped to [`MAX_GUEST_PRIORITY`] (`254`), reserving `255`
    /// ([`IDLE_PRIORITY`]) exclusively for the idle context.
    #[allow(clippy::too_many_arguments)]
    pub fn register_vcpu(
        &mut self,
        vm_id: VmId,
        vcpu_id: VcpuId,
        pcpu_id: u32,
        priority: u8,
        policy: SchedPolicy,
        time_slice_ticks: u32,
        initial_state: VcpuState,
    ) -> Result<(), SchedError> {
        if (pcpu_id as usize) >= self.pcpu_queues.len() {
            return Err(SchedError::InvalidPcpu(pcpu_id));
        }
        let key = VcpuKey::new(vm_id, vcpu_id);
        if self.lookup_idx(key).is_some() {
            return Err(SchedError::DuplicateVcpu(key));
        }
        let clamped_prio = priority.min(MAX_GUEST_PRIORITY);
        let effective_state = if self.is_vm_faulted(vm_id) {
            VcpuState::Faulted
        } else if initial_state == VcpuState::Running {
            VcpuState::Ready
        } else {
            initial_state
        };
        let slice = time_slice_ticks.max(1);
        let entry_idx = self.entries.len();
        self.entries.push(SchedEntry {
            key,
            pcpu_id,
            priority: clamped_prio,
            policy,
            time_slice_ticks: slice,
            remaining_ticks: slice,
            state: effective_state,
            in_queue: false,
            prev_in_q: NONE_IDX,
            next_in_q: NONE_IDX,
        });
        self.insert_idx(key, entry_idx);
        if effective_state == VcpuState::Ready {
            self.pcpu_queues[pcpu_id as usize].push_ready_idx(entry_idx, &mut self.entries);
        }
        Ok(())
    }

    /// Removes a quiesced VM from the run queues and releases its scheduler slots.
    pub(crate) fn unregister_vm(&mut self, vm_id: VmId) {
        for idx in (0..self.entries.len()).rev() {
            if self.entries[idx].key.vm_id != vm_id {
                continue;
            }
            let key = self.entries[idx].key;
            let queue = &mut self.pcpu_queues[self.entries[idx].pcpu_id as usize];
            queue.remove_idx(idx, &mut self.entries);
            if queue.current_idx == Some(idx) {
                queue.current_idx = None;
                queue.current_key = None;
            }
            if key.vm_id.as_usize() < FAST_VM_SLOTS && key.vcpu_id.as_usize() < FAST_VCPU_SLOTS {
                self.fast_index[key.vm_id.as_usize()][key.vcpu_id.as_usize()] = NONE_IDX;
            } else {
                self.ext_index.remove(&key);
            }
            self.entries.swap_remove(idx);
            if idx == self.entries.len() {
                continue;
            }
            // Repair the links pointing at the entry moved from the end of the vector.
            let moved = &self.entries[idx];
            let (key, priority, prev, next) =
                (moved.key, moved.priority, moved.prev_in_q, moved.next_in_q);
            let queue = &mut self.pcpu_queues[moved.pcpu_id as usize];
            if queue.current_idx == Some(self.entries.len()) {
                queue.current_idx = Some(idx);
            }
            if moved.in_queue {
                let bucket = &mut queue.buckets[priority as usize];
                if prev == NONE_IDX {
                    bucket.head = idx as u32;
                } else {
                    self.entries[prev as usize].next_in_q = idx as u32;
                }
                if next == NONE_IDX {
                    bucket.tail = idx as u32;
                } else {
                    self.entries[next as usize].prev_in_q = idx as u32;
                }
            }
            self.insert_idx(key, idx);
        }
        self.faulted_vms.retain(|(id, _)| *id != vm_id);
    }

    /// Returns the effective (clamped) priority of `key`, if registered.
    #[inline]
    pub fn vcpu_priority(&self, key: VcpuKey) -> Option<u8> {
        let idx = self.lookup_idx(key)?;
        Some(self.entries[idx].priority)
    }

    /// Returns the current [`VcpuState`] of `key`.
    #[inline]
    pub fn vcpu_state(&self, key: VcpuKey) -> Option<VcpuState> {
        let idx = self.lookup_idx(key)?;
        Some(self.entries[idx].state)
    }

    /// Returns the currently running vCPU on `pcpu_id`, if any.
    #[inline]
    pub fn current_vcpu(&self, pcpu_id: u32) -> Option<VcpuKey> {
        self.pcpu_queues
            .get(pcpu_id as usize)
            .and_then(|q| q.current_key)
    }

    /// Returns the number of preemptions recorded on `pcpu_id`.
    #[inline]
    pub fn preempt_count(&self, pcpu_id: u32) -> u64 {
        self.pcpu_queues
            .get(pcpu_id as usize)
            .map_or(0, |q| q.preempt_count)
    }

    /// Returns `true` if `vm_id` has been marked faulted by fault containment.
    #[inline]
    pub fn is_vm_faulted(&self, vm_id: VmId) -> bool {
        self.faulted_vms.iter().any(|&(id, _)| id == vm_id)
    }

    /// Makes a `Created` or `Blocked` vCPU `Ready` and checks whether it immediately preempts
    /// the currently running vCPU on its pinned physical CPU in O(1).
    #[inline]
    pub fn wake_vcpu(&mut self, key: VcpuKey) -> Result<SchedDecision, SchedError> {
        self.wake_vcpu_inner(key, false)
    }

    /// Powers on a `Created` or `Halted` vCPU (e.g., via PSCI `CPU_ON`), refusing `Faulted` vCPUs.
    #[inline]
    pub fn online_vcpu(&mut self, key: VcpuKey) -> Result<SchedDecision, SchedError> {
        self.wake_vcpu_inner(key, true)
    }

    #[inline(always)]
    fn wake_vcpu_inner(
        &mut self,
        key: VcpuKey,
        allow_halted: bool,
    ) -> Result<SchedDecision, SchedError> {
        let idx = self.lookup_idx(key).ok_or(SchedError::UnknownVcpu(key))?;
        let pcpu = self.entries[idx].pcpu_id as usize;
        let state = self.entries[idx].state;
        if state == VcpuState::Faulted || (!allow_halted && state == VcpuState::Halted) {
            return Ok(SchedDecision::KeepRunning(
                self.pcpu_queues[pcpu].current_key,
            ));
        }

        if self.pcpu_queues[pcpu].current_idx == Some(idx) {
            self.entries[idx].state = VcpuState::Running;
            return Ok(SchedDecision::KeepRunning(Some(key)));
        }

        let woken_prio = self.entries[idx].priority;
        if let Some(cur_idx) = self.pcpu_queues[pcpu].current_idx {
            let cur_key = self.entries[cur_idx].key;
            if woken_prio < self.entries[cur_idx].priority {
                self.pcpu_queues[pcpu].remove_idx(idx, &mut self.entries);
                self.entries[cur_idx].state = VcpuState::Ready;
                self.pcpu_queues[pcpu].push_ready_idx(cur_idx, &mut self.entries);

                self.entries[idx].state = VcpuState::Running;
                self.entries[idx].remaining_ticks = self.entries[idx].time_slice_ticks;
                self.pcpu_queues[pcpu].current_idx = Some(idx);
                self.pcpu_queues[pcpu].current_key = Some(key);
                self.pcpu_queues[pcpu].preempt_count += 1;
                return Ok(SchedDecision::Preempt {
                    from: Some(cur_key),
                    to: key,
                });
            }
        } else {
            self.pcpu_queues[pcpu].remove_idx(idx, &mut self.entries);
            self.entries[idx].state = VcpuState::Running;
            self.entries[idx].remaining_ticks = self.entries[idx].time_slice_ticks;
            self.pcpu_queues[pcpu].current_idx = Some(idx);
            self.pcpu_queues[pcpu].current_key = Some(key);
            return Ok(SchedDecision::Preempt {
                from: None,
                to: key,
            });
        }

        self.entries[idx].state = VcpuState::Ready;
        self.pcpu_queues[pcpu].push_ready_idx(idx, &mut self.entries);
        Ok(SchedDecision::KeepRunning(
            self.pcpu_queues[pcpu].current_key,
        ))
    }

    /// Blocks `key` (e.g. WFI or `CPU_SUSPEND`) and picks the next runnable vCPU on its pCPU.
    #[inline]
    pub fn block_vcpu(&mut self, key: VcpuKey) -> Result<SchedDecision, SchedError> {
        self.transition_non_runnable(key, VcpuState::Blocked)
    }

    /// Halts `key` (e.g. `CPU_OFF` or `SYSTEM_OFF`) and picks the next runnable vCPU on its pCPU.
    #[inline]
    pub fn halt_vcpu(&mut self, key: VcpuKey) -> Result<SchedDecision, SchedError> {
        self.transition_non_runnable(key, VcpuState::Halted)
    }

    /// Explicitly yields the current vCPU to the back of its priority queue and reschedules.
    #[inline]
    pub fn yield_current(&mut self, pcpu_id: u32) -> SchedDecision {
        let pcpu = pcpu_id as usize;
        if pcpu >= self.pcpu_queues.len() {
            return SchedDecision::Idle;
        }
        let Some(cur_idx) = self.pcpu_queues[pcpu].current_idx else {
            return self.schedule_next_with_prev(pcpu_id, None);
        };
        let cur_key = self.entries[cur_idx].key;
        self.entries[cur_idx].state = VcpuState::Ready;
        self.entries[cur_idx].remaining_ticks = self.entries[cur_idx].time_slice_ticks;
        self.pcpu_queues[pcpu].current_idx = None;
        self.pcpu_queues[pcpu].current_key = None;
        self.pcpu_queues[pcpu].push_ready_idx(cur_idx, &mut self.entries);

        match self.schedule_next_with_prev(pcpu_id, Some(cur_key)) {
            SchedDecision::Preempt { to, .. } if to == cur_key => {
                SchedDecision::KeepRunning(Some(cur_key))
            }
            other => other,
        }
    }

    /// Advances one timer tick on `pcpu_id` in O(1), performing preemptive priority &
    /// round-robin time-slice rotation without ever migrating vCPUs across physical CPUs.
    #[inline]
    pub fn on_timer_tick(&mut self, pcpu_id: u32) -> SchedDecision {
        let pcpu = pcpu_id as usize;
        if pcpu >= self.pcpu_queues.len() {
            return SchedDecision::Idle;
        }

        let Some(cur_idx) = self.pcpu_queues[pcpu].current_idx else {
            return self.schedule_next_with_prev(pcpu_id, None);
        };
        let cur_key = self.entries[cur_idx].key;
        let cur_prio = self.entries[cur_idx].priority;
        let best_ready_prio = self.pcpu_queues[pcpu].highest_ready_priority();

        if let Some(best) = best_ready_prio {
            if best < cur_prio {
                self.entries[cur_idx].state = VcpuState::Ready;
                self.pcpu_queues[pcpu].push_ready_idx(cur_idx, &mut self.entries);
                self.pcpu_queues[pcpu].current_idx = None;
                self.pcpu_queues[pcpu].current_key = None;
                return self.schedule_next_with_prev(pcpu_id, Some(cur_key));
            }
        }

        if self.entries[cur_idx].remaining_ticks > 1 {
            self.entries[cur_idx].remaining_ticks -= 1;
            return SchedDecision::KeepRunning(Some(cur_key));
        }

        self.entries[cur_idx].remaining_ticks = self.entries[cur_idx].time_slice_ticks;
        let has_peer = best_ready_prio.is_some_and(|p| p <= cur_prio);
        if has_peer
            && matches!(
                self.entries[cur_idx].policy,
                SchedPolicy::RoundRobin | SchedPolicy::StaticPriority | SchedPolicy::RateMonotonic
            )
        {
            self.entries[cur_idx].state = VcpuState::Ready;
            self.pcpu_queues[pcpu].push_ready_idx(cur_idx, &mut self.entries);
            self.pcpu_queues[pcpu].current_idx = None;
            self.pcpu_queues[pcpu].current_key = None;
            return self.schedule_next_with_prev(pcpu_id, Some(cur_key));
        }

        SchedDecision::KeepRunning(Some(cur_key))
    }

    /// Selects and dispatches the highest-priority ready vCPU on `pcpu_id`, without
    /// orphaning an already-running vCPU.
    #[inline]
    pub fn schedule_next(&mut self, pcpu_id: u32) -> SchedDecision {
        let pcpu = pcpu_id as usize;
        if pcpu >= self.pcpu_queues.len() {
            return SchedDecision::Idle;
        }
        if let Some(cur_idx) = self.pcpu_queues[pcpu].current_idx {
            let cur_key = self.entries[cur_idx].key;
            let cur_prio = self.entries[cur_idx].priority;
            if let Some(best_prio) = self.pcpu_queues[pcpu].highest_ready_priority() {
                if best_prio < cur_prio {
                    self.entries[cur_idx].state = VcpuState::Ready;
                    self.pcpu_queues[pcpu].push_ready_idx(cur_idx, &mut self.entries);
                    self.pcpu_queues[pcpu].current_idx = None;
                    self.pcpu_queues[pcpu].current_key = None;
                    return self.schedule_next_with_prev(pcpu_id, Some(cur_key));
                }
            }
            return SchedDecision::KeepRunning(Some(cur_key));
        }
        self.schedule_next_with_prev(pcpu_id, None)
    }

    /// Isolates a faulting VM by moving ALL of its vCPUs to [`VcpuState::Faulted`], removing them
    /// from every pCPU runqueue, and immediately rescheduling affected pCPUs.
    #[cold]
    pub fn fault_contain_vm(
        &mut self,
        vm_id: VmId,
        reason: FaultReason,
    ) -> Vec<(u32, SchedDecision)> {
        if !self.is_vm_faulted(vm_id) {
            self.faulted_vms.push((vm_id, reason));
        }
        let mut affected_pcpus = Vec::new();
        for idx in 0..self.entries.len() {
            if self.entries[idx].key.vm_id == vm_id {
                self.entries[idx].state = VcpuState::Faulted;
                let pcpu_id = self.entries[idx].pcpu_id;
                let pcpu = pcpu_id as usize;
                self.pcpu_queues[pcpu].remove_idx(idx, &mut self.entries);
                if self.pcpu_queues[pcpu].current_idx == Some(idx) {
                    self.pcpu_queues[pcpu].current_idx = None;
                    self.pcpu_queues[pcpu].current_key = None;
                }
                if !affected_pcpus.contains(&pcpu_id) {
                    affected_pcpus.push(pcpu_id);
                }
            }
        }
        affected_pcpus
            .into_iter()
            .map(|pcpu| (pcpu, self.schedule_next(pcpu)))
            .collect()
    }

    /// Transitions all vCPUs of `vm_id` to [`VcpuState::Halted`] and reschedules affected pCPUs.
    pub fn halt_vm(&mut self, vm_id: VmId) -> Vec<(u32, SchedDecision)> {
        let mut affected_pcpus = Vec::new();
        for idx in 0..self.entries.len() {
            if self.entries[idx].key.vm_id == vm_id {
                if self.entries[idx].state != VcpuState::Faulted {
                    self.entries[idx].state = VcpuState::Halted;
                }
                let pcpu_id = self.entries[idx].pcpu_id;
                let pcpu = pcpu_id as usize;
                self.pcpu_queues[pcpu].remove_idx(idx, &mut self.entries);
                if self.pcpu_queues[pcpu].current_idx == Some(idx) {
                    self.pcpu_queues[pcpu].current_idx = None;
                    self.pcpu_queues[pcpu].current_key = None;
                }
                if !affected_pcpus.contains(&pcpu_id) {
                    affected_pcpus.push(pcpu_id);
                }
            }
        }
        affected_pcpus
            .into_iter()
            .map(|pcpu| (pcpu, self.schedule_next(pcpu)))
            .collect()
    }

    #[inline]
    fn transition_non_runnable(
        &mut self,
        key: VcpuKey,
        new_state: VcpuState,
    ) -> Result<SchedDecision, SchedError> {
        let idx = self.lookup_idx(key).ok_or(SchedError::UnknownVcpu(key))?;
        let pcpu = self.entries[idx].pcpu_id;
        let pcpu_u = pcpu as usize;
        if self.entries[idx].state == VcpuState::Faulted {
            return Ok(SchedDecision::KeepRunning(
                self.pcpu_queues[pcpu_u].current_key,
            ));
        }
        self.entries[idx].state = new_state;
        self.pcpu_queues[pcpu_u].remove_idx(idx, &mut self.entries);
        if self.pcpu_queues[pcpu_u].current_idx == Some(idx) {
            self.pcpu_queues[pcpu_u].current_idx = None;
            self.pcpu_queues[pcpu_u].current_key = None;
            return Ok(self.schedule_next_with_prev(pcpu, Some(key)));
        }
        Ok(SchedDecision::KeepRunning(
            self.pcpu_queues[pcpu_u].current_key,
        ))
    }

    #[inline]
    fn schedule_next_with_prev(&mut self, pcpu_id: u32, prev: Option<VcpuKey>) -> SchedDecision {
        let pcpu = pcpu_id as usize;
        if pcpu >= self.pcpu_queues.len() {
            return SchedDecision::Idle;
        }
        if let Some(next_idx) = self.pcpu_queues[pcpu].pop_highest_idx(&mut self.entries) {
            let entry = &mut self.entries[next_idx];
            entry.state = VcpuState::Running;
            entry.remaining_ticks = entry.time_slice_ticks;
            let next_key = entry.key;
            self.pcpu_queues[pcpu].current_idx = Some(next_idx);
            self.pcpu_queues[pcpu].current_key = Some(next_key);
            if prev.is_some() && prev != Some(next_key) {
                self.pcpu_queues[pcpu].preempt_count += 1;
            }
            return SchedDecision::Preempt {
                from: prev,
                to: next_key,
            };
        }
        self.pcpu_queues[pcpu].current_idx = None;
        self.pcpu_queues[pcpu].current_key = None;
        SchedDecision::Idle
    }
}

#[cfg(test)]
mod tests;
