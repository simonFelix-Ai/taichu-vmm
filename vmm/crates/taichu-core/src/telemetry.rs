// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! Lock-free / IRQ-safe ring-buffer audit & telemetry logger.
//!
//! Replaces legacy global `printk` / `LOG_TAG` mutable buffers with fixed-size,
//! allocation-free, IRQ-safe structured audit events suitable for EL2 and hypercall export.

use alloc::vec::Vec;
use core::fmt;
use core::sync::atomic::{AtomicU8, Ordering};

use taichu_arch::{VcpuId, VmId};

use crate::sync::IrqSafeSpinLock;

/// Severity level for hypervisor audit & telemetry records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum LogLevel {
    Trace = 0,
    Debug = 1,
    Info = 2,
    Warn = 3,
    Error = 4,
    Fatal = 5,
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
            Self::Fatal => "FATAL",
        };
        f.write_str(label)
    }
}

/// Structured audit event classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum AuditEventKind {
    None = 0,
    BootInit = 1,
    VmCreated = 2,
    VmShutdown = 3,
    VmReset = 4,
    VmFaulted = 5,
    VcpuOnline = 6,
    VcpuOffline = 7,
    VcpuPreempted = 8,
    MmioTrap = 9,
    SysRegAclDenied = 10,
    SysRegAclFiltered = 11,
    Hypercall = 12,
    IvshmemDoorbell = 13,
    VirtioNotify = 14,
    AllocatorOom = 15,
    AllocatorDoubleFree = 16,
    IrqInjected = 17,
    SecurityViolation = 18,
    VmRemoved = 19,
}

/// Fixed-size structured telemetry record (allocation-free, `Copy`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuditEvent {
    pub seq: u64,
    pub timestamp_ticks: u64,
    pub vm_id: VmId,
    pub vcpu_id: VcpuId,
    pub level: LogLevel,
    pub kind: AuditEventKind,
    pub code: u32,
    pub addr: u64,
    pub detail: u64,
}

impl AuditEvent {
    /// Empty sentinel record used to initialize fixed ring storage.
    pub const EMPTY: Self = Self {
        seq: 0,
        timestamp_ticks: 0,
        vm_id: VmId::HYPERVISOR,
        vcpu_id: VcpuId::BSP,
        level: LogLevel::Info,
        kind: AuditEventKind::None,
        code: 0,
        addr: 0,
        detail: 0,
    };
}

struct TelemetryInner<const N: usize> {
    buffer: [AuditEvent; N],
    head: usize,
    len: usize,
    next_seq: u64,
    total_recorded: u64,
    dropped: u64,
    min_level: LogLevel,
}

impl<const N: usize> TelemetryInner<N> {
    const fn new(min_level: LogLevel) -> Self {
        Self {
            buffer: [AuditEvent::EMPTY; N],
            head: 0,
            len: 0,
            next_seq: 1,
            total_recorded: 0,
            dropped: 0,
            min_level,
        }
    }
}

/// Fixed-capacity IRQ-safe circular buffer for hypervisor audit & telemetry events.
pub struct TelemetryRing<const N: usize = 256> {
    // Reject filtered events without masking IRQs or acquiring the ring lock.
    // The locked threshold remains authoritative for events that pass this check.
    filter: AtomicU8,
    inner: IrqSafeSpinLock<TelemetryInner<N>>,
}

impl<const N: usize> TelemetryRing<N> {
    /// Creates an empty [`TelemetryRing`] filtering events below `min_level`.
    pub const fn new(min_level: LogLevel) -> Self {
        Self {
            filter: AtomicU8::new(min_level as u8),
            inner: IrqSafeSpinLock::new(TelemetryInner::new(min_level)),
        }
    }

    /// Sets the minimum [`LogLevel`] recorded by this ring.
    pub fn set_min_level(&self, level: LogLevel) {
        let mut g = self.inner.lock();
        g.min_level = level;
        // Serialize concurrent setters and publish before releasing the guard.
        self.filter.store(level as u8, Ordering::Release);
    }

    /// Returns the current minimum [`LogLevel`].
    pub fn min_level(&self) -> LogLevel {
        self.inner.lock().min_level
    }

    /// Records an audit event if `level >= min_level`, overwriting the oldest entry when full.
    /// Returns the assigned monotonic sequence number, or `None` if filtered or `N == 0`.
    #[allow(clippy::too_many_arguments)]
    pub fn record(
        &self,
        level: LogLevel,
        kind: AuditEventKind,
        vm_id: VmId,
        vcpu_id: VcpuId,
        timestamp_ticks: u64,
        code: u32,
        addr: u64,
        detail: u64,
    ) -> Option<u64> {
        if N == 0 || (level as u8) < self.filter.load(Ordering::Acquire) {
            return None;
        }
        let mut g = self.inner.lock();
        // A setter may have raised the threshold while we waited for the lock.
        if level < g.min_level {
            return None;
        }
        let seq = g.next_seq;
        // Wrap `u64::MAX -> 1` so `seq == 0` remains reserved for `AuditEvent::EMPTY`.
        g.next_seq = if seq == u64::MAX { 1 } else { seq + 1 };
        g.total_recorded = g.total_recorded.saturating_add(1);
        let idx = g.head;
        g.buffer[idx] = AuditEvent {
            seq,
            timestamp_ticks,
            vm_id,
            vcpu_id,
            level,
            kind,
            code,
            addr,
            detail,
        };
        g.head = (idx + 1) % N;
        if g.len < N {
            g.len += 1;
        } else {
            g.dropped = g.dropped.saturating_add(1);
        }
        Some(seq)
    }

    /// Returns the number of buffered events currently retained (`<= N`).
    pub fn len(&self) -> usize {
        self.inner.lock().len
    }

    /// Returns `true` when no events are currently buffered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the total number of events overwritten due to ring wrap-around.
    pub fn dropped_count(&self) -> u64 {
        self.inner.lock().dropped
    }

    /// Returns total events recorded (including wrapped/overwritten events).
    pub fn total_recorded(&self) -> u64 {
        self.inner.lock().total_recorded
    }

    /// Allocation-free query returning `(total_recorded, buffered_len, event_at_index)` in
    /// chronological order (oldest = `0`).
    pub fn get_at(&self, index: usize) -> (u64, usize, Option<AuditEvent>) {
        if N == 0 {
            return (0, 0, None);
        }
        let g = self.inner.lock();
        let total = g.total_recorded;
        let len = g.len;
        let ev = if index < len {
            let oldest = if len == N { g.head } else { 0 };
            let slot = (oldest + index) % N;
            Some(g.buffer[slot])
        } else {
            None
        };
        (total, len, ev)
    }

    /// Returns a chronological snapshot (oldest to newest) of up to `max_events` recent records.
    pub fn snapshot(&self, max_events: usize) -> Vec<AuditEvent> {
        if N == 0 || max_events == 0 {
            return Vec::new();
        }
        let g = self.inner.lock();
        let count = g.len.min(max_events);
        let mut out = Vec::with_capacity(count);
        let oldest = if g.len == N { g.head } else { 0 };
        let skip = g.len.saturating_sub(count);
        for i in skip..g.len {
            let slot = (oldest + i) % N;
            out.push(g.buffer[slot]);
        }
        out
    }

    /// Drains all buffered events in chronological order (oldest to newest).
    pub fn drain_all(&self) -> Vec<AuditEvent> {
        if N == 0 {
            return Vec::new();
        }
        let mut g = self.inner.lock();
        let count = g.len;
        let mut out = Vec::with_capacity(count);
        let oldest = if g.len == N { g.head } else { 0 };
        for i in 0..count {
            let slot = (oldest + i) % N;
            out.push(g.buffer[slot]);
        }
        g.head = 0;
        g.len = 0;
        out
    }
}

/// Default hypervisor telemetry ring capacity.
pub const DEFAULT_TELEMETRY_CAPACITY: usize = 256;

/// Global EL2 telemetry ring buffer.
pub static GLOBAL_TELEMETRY: TelemetryRing<DEFAULT_TELEMETRY_CAPACITY> =
    TelemetryRing::new(LogLevel::Info);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_filter_tracks_runtime_changes_without_consuming_slots() {
        let ring = TelemetryRing::<1>::new(LogLevel::Info);
        let record = |level| {
            ring.record(
                level,
                AuditEventKind::Hypercall,
                VmId::DOM0,
                VcpuId::BSP,
                0,
                0,
                0,
                0,
            )
        };
        assert_eq!(record(LogLevel::Debug), None);
        ring.set_min_level(LogLevel::Debug);
        assert_eq!(ring.min_level(), LogLevel::Debug);
        assert_eq!(record(LogLevel::Debug), Some(1));
        ring.set_min_level(LogLevel::Warn);
        assert_eq!(record(LogLevel::Info), None);
        assert_eq!(ring.dropped_count(), 0);
        assert_eq!(record(LogLevel::Warn), Some(2));
        assert_eq!(ring.total_recorded(), 2);
        assert_eq!(ring.dropped_count(), 1);
    }

    #[test]
    fn telemetry_ring_wrap_and_filter() {
        let ring: TelemetryRing<4> = TelemetryRing::new(LogLevel::Info);
        assert!(ring
            .record(
                LogLevel::Debug,
                AuditEventKind::MmioTrap,
                VmId::DOM0,
                VcpuId::BSP,
                1,
                0,
                0,
                0
            )
            .is_none());

        for i in 1..=6u64 {
            assert_eq!(
                ring.record(
                    LogLevel::Warn,
                    AuditEventKind::SysRegAclDenied,
                    VmId::new(1),
                    VcpuId::BSP,
                    i * 10,
                    i as u32,
                    0xFDD2_0000 + i * 4,
                    i
                ),
                Some(i)
            );
        }

        assert_eq!(ring.len(), 4);
        assert_eq!(ring.dropped_count(), 2);
        assert_eq!(ring.total_recorded(), 6);
        let snap = ring.snapshot(10);
        assert_eq!(snap.len(), 4);
        assert_eq!(snap[0].seq, 3);
        assert_eq!(snap[3].seq, 6);
        let (total, buffered, ev0) = ring.get_at(0);
        assert_eq!(total, 6);
        assert_eq!(buffered, 4);
        assert_eq!(ev0.unwrap().seq, 3);
        assert!(ring.get_at(4).2.is_none());
    }

    #[test]
    fn telemetry_ring_sequence_wrap_around() {
        let ring: TelemetryRing<2> = TelemetryRing::new(LogLevel::Info);
        {
            let mut g = ring.inner.lock();
            g.next_seq = u64::MAX;
            g.total_recorded = u64::MAX - 1;
        }
        let s1 = ring
            .record(
                LogLevel::Info,
                AuditEventKind::Hypercall,
                VmId::DOM0,
                VcpuId::BSP,
                1,
                0,
                0,
                0,
            )
            .unwrap();
        assert_eq!(s1, u64::MAX);
        assert_eq!(ring.total_recorded(), u64::MAX);

        // Next sequence must wrap to 1 (never 0 sentinel) and total_recorded must saturate, not drop to 0!
        let s2 = ring
            .record(
                LogLevel::Info,
                AuditEventKind::Hypercall,
                VmId::DOM0,
                VcpuId::BSP,
                2,
                0,
                0,
                0,
            )
            .unwrap();
        assert_eq!(s2, 1);
        assert_eq!(ring.total_recorded(), u64::MAX);
        let snap = ring.snapshot(2);
        assert_eq!(snap[0].seq, u64::MAX);
        assert_eq!(snap[1].seq, 1);
    }
}
