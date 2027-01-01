// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use super::*;

fn register(sched: &mut PriorityScheduler, id: u16, priority: u8, state: VcpuState) -> VcpuKey {
    let key = VcpuKey::new(VmId::new(id), VcpuId::BSP);
    sched
        .register_vcpu(
            key.vm_id,
            key.vcpu_id,
            0,
            priority,
            SchedPolicy::RoundRobin,
            1,
            state,
        )
        .unwrap();
    key
}

#[test]
fn wake_on_idle_cpu_respects_ready_priority_and_fifo() {
    for priority in [20, 100] {
        let mut sched = PriorityScheduler::new(1);
        let first = register(&mut sched, 1, 20, VcpuState::Ready);
        let waking = register(&mut sched, 2, priority, VcpuState::Blocked);

        assert_eq!(
            sched.wake_vcpu(waking).unwrap(),
            SchedDecision::Preempt {
                from: None,
                to: first
            }
        );
        assert_eq!(sched.vcpu_state(waking), Some(VcpuState::Ready));
        assert_eq!(sched.preempt_count(0), 0);
        sched.block_vcpu(first).unwrap();
        assert_eq!(sched.current_vcpu(0), Some(waking));
        assert_eq!(sched.block_vcpu(waking).unwrap(), SchedDecision::Idle);
    }
}

#[test]
fn online_considers_a_new_higher_priority_ready_vcpu() {
    let mut sched = PriorityScheduler::new(1);
    let low = register(&mut sched, 1, 180, VcpuState::Ready);
    sched.schedule_next(0);
    let mid = register(&mut sched, 2, 100, VcpuState::Halted);
    let high = register(&mut sched, 3, 20, VcpuState::Ready);
    assert_eq!(
        sched.online_vcpu(mid).unwrap(),
        SchedDecision::Preempt {
            from: Some(low),
            to: high
        }
    );
    assert_eq!(sched.preempt_count(0), 1);
    assert_eq!(sched.vcpu_state(mid), Some(VcpuState::Ready));
    assert_eq!(sched.vcpu_state(low), Some(VcpuState::Ready));
    sched.block_vcpu(high).unwrap();
    assert_eq!(sched.current_vcpu(0), Some(mid));
}

#[test]
fn priority_preemption_and_fault_containment() {
    let mut sched = PriorityScheduler::new(4);
    let dom0 = VcpuKey::new(VmId::new(0), VcpuId::new(0));
    let rtos = VcpuKey::new(VmId::new(1), VcpuId::new(0));
    let other = VcpuKey::new(VmId::new(2), VcpuId::new(0));

    sched
        .register_vcpu(
            dom0.vm_id,
            dom0.vcpu_id,
            0,
            100,
            SchedPolicy::StaticPriority,
            4,
            VcpuState::Ready,
        )
        .unwrap();
    sched
        .register_vcpu(
            rtos.vm_id,
            rtos.vcpu_id,
            0,
            50,
            SchedPolicy::StaticPriority,
            4,
            VcpuState::Blocked,
        )
        .unwrap();
    sched
        .register_vcpu(
            other.vm_id,
            other.vcpu_id,
            0,
            120,
            SchedPolicy::StaticPriority,
            4,
            VcpuState::Ready,
        )
        .unwrap();

    assert_eq!(
        sched.schedule_next(0),
        SchedDecision::Preempt {
            from: None,
            to: dom0
        }
    );
    assert_eq!(sched.current_vcpu(0), Some(dom0));

    assert_eq!(
        sched.wake_vcpu(rtos).unwrap(),
        SchedDecision::Preempt {
            from: Some(dom0),
            to: rtos
        }
    );
    assert_eq!(sched.preempt_count(0), 1);

    let res = sched.fault_contain_vm(rtos.vm_id, FaultReason::DataAbort);
    assert!(sched.is_vm_faulted(rtos.vm_id));
    assert_eq!(sched.vcpu_state(rtos), Some(VcpuState::Faulted));
    assert_eq!(
        res,
        vec![(
            0,
            SchedDecision::Preempt {
                from: None,
                to: dom0
            }
        )]
    );
    assert_eq!(
        sched.wake_vcpu(rtos).unwrap(),
        SchedDecision::KeepRunning(Some(dom0))
    );
}

#[test]
fn round_robin_same_priority_and_static_pinning() {
    let mut sched = PriorityScheduler::new(2);
    let a = VcpuKey::new(VmId::new(1), VcpuId::new(0));
    let b = VcpuKey::new(VmId::new(2), VcpuId::new(0));
    let c = VcpuKey::new(VmId::new(3), VcpuId::new(0));

    sched
        .register_vcpu(
            a.vm_id,
            a.vcpu_id,
            0,
            100,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Ready,
        )
        .unwrap();
    sched
        .register_vcpu(
            b.vm_id,
            b.vcpu_id,
            0,
            100,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Ready,
        )
        .unwrap();
    sched
        .register_vcpu(
            c.vm_id,
            c.vcpu_id,
            1,
            100,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Ready,
        )
        .unwrap();

    assert_eq!(
        sched.schedule_next(0),
        SchedDecision::Preempt { from: None, to: a }
    );
    assert_eq!(
        sched.schedule_next(1),
        SchedDecision::Preempt { from: None, to: c }
    );

    assert_eq!(sched.on_timer_tick(0), SchedDecision::KeepRunning(Some(a)));
    assert_eq!(
        sched.on_timer_tick(0),
        SchedDecision::Preempt {
            from: Some(a),
            to: b
        }
    );
    assert_eq!(sched.current_vcpu(1), Some(c));
}

#[test]
fn priority_clamping_reserves_idle_255() {
    let mut sched = PriorityScheduler::new(1);
    let guest = VcpuKey::new(VmId::new(1), VcpuId::new(0));
    sched
        .register_vcpu(
            guest.vm_id,
            guest.vcpu_id,
            0,
            IDLE_PRIORITY,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Ready,
        )
        .unwrap();
    assert_eq!(sched.vcpu_priority(guest), Some(MAX_GUEST_PRIORITY));
    assert_ne!(sched.vcpu_priority(guest), Some(IDLE_PRIORITY));
}

#[test]
fn schedule_next_does_not_orphan_running_vcpu_and_wake_removes_from_queue() {
    let mut sched = PriorityScheduler::new(1);
    let hi = VcpuKey::new(VmId::new(1), VcpuId::new(0));
    let lo = VcpuKey::new(VmId::new(2), VcpuId::new(0));

    sched
        .register_vcpu(
            hi.vm_id,
            hi.vcpu_id,
            0,
            20,
            SchedPolicy::StaticPriority,
            4,
            VcpuState::Ready,
        )
        .unwrap();
    sched
        .register_vcpu(
            lo.vm_id,
            lo.vcpu_id,
            0,
            100,
            SchedPolicy::StaticPriority,
            4,
            VcpuState::Ready,
        )
        .unwrap();

    // Calling wake_vcpu on an already-Ready vCPU while pCPU is idle must remove it from ready queue.
    assert_eq!(
        sched.wake_vcpu(hi).unwrap(),
        SchedDecision::Preempt { from: None, to: hi }
    );
    assert_eq!(sched.current_vcpu(0), Some(hi));
    // Repeated schedule_next must keep `hi` running instead of orphaning it!
    assert_eq!(sched.schedule_next(0), SchedDecision::KeepRunning(Some(hi)));
    assert_eq!(sched.vcpu_state(hi), Some(VcpuState::Running));

    // Blocking `hi` switches cleanly to `lo` (never re-popping `hi` from a stale ready queue entry).
    assert_eq!(
        sched.block_vcpu(hi).unwrap(),
        SchedDecision::Preempt {
            from: Some(hi),
            to: lo
        }
    );
    assert_eq!(sched.vcpu_state(hi), Some(VcpuState::Blocked));
    assert_eq!(sched.current_vcpu(0), Some(lo));
}

#[test]
fn faulted_vcpu_cannot_be_resurrected_and_online_restarts_halted() {
    let mut sched = PriorityScheduler::new(1);
    let v0 = VcpuKey::new(VmId::new(1), VcpuId::new(0));
    let v1 = VcpuKey::new(VmId::new(1), VcpuId::new(1));
    let healthy = VcpuKey::new(VmId::new(2), VcpuId::new(0));

    sched
        .register_vcpu(
            v0.vm_id,
            v0.vcpu_id,
            0,
            50,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Ready,
        )
        .unwrap();
    sched
        .register_vcpu(
            v1.vm_id,
            v1.vcpu_id,
            0,
            50,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Halted,
        )
        .unwrap();
    sched
        .register_vcpu(
            healthy.vm_id,
            healthy.vcpu_id,
            0,
            100,
            SchedPolicy::RoundRobin,
            2,
            VcpuState::Ready,
        )
        .unwrap();

    assert_eq!(
        sched.schedule_next(0),
        SchedDecision::Preempt { from: None, to: v0 }
    );
    // A late block request must not make an offline vCPU eligible for a normal wake.
    sched.block_vcpu(v1).unwrap();
    assert_eq!(sched.vcpu_state(v1), Some(VcpuState::Halted));
    assert_eq!(
        sched.wake_vcpu(v1).unwrap(),
        SchedDecision::KeepRunning(Some(v0))
    );
    assert_eq!(sched.vcpu_state(v1), Some(VcpuState::Halted));
    // Explicit online_vcpu (PSCI CPU_ON) transitions Halted -> Ready!
    assert_eq!(
        sched.online_vcpu(v1).unwrap(),
        SchedDecision::KeepRunning(Some(v0))
    );
    assert_eq!(sched.vcpu_state(v1), Some(VcpuState::Ready));

    // Fault containment permanently isolates VM 1; block_vcpu / wake_vcpu / online_vcpu cannot resurrect it.
    sched.fault_contain_vm(v0.vm_id, FaultReason::SecurityViolation);
    assert_eq!(sched.current_vcpu(0), Some(healthy));
    let _ = sched.block_vcpu(v0).unwrap();
    assert_eq!(sched.vcpu_state(v0), Some(VcpuState::Faulted));
    assert_eq!(
        sched.wake_vcpu(v0).unwrap(),
        SchedDecision::KeepRunning(Some(healthy))
    );
    assert_eq!(
        sched.online_vcpu(v0).unwrap(),
        SchedDecision::KeepRunning(Some(healthy))
    );
    assert_eq!(sched.vcpu_state(v0), Some(VcpuState::Faulted));
}
