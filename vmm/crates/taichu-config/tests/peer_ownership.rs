// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2027 Hyper-1 Project Contributors

use taichu_config::{auto_fix_config, qemu_virt_preset, validate_config, IvshmemPeer};

#[test]
fn repair_never_invents_an_owner_for_an_unknown_or_duplicate_peer() {
    let mut cfg = qemu_virt_preset();
    let owner = cfg.ivshmem_channels[0].peers[1].clone();
    cfg.ivshmem_channels[0].peers = vec![
        IvshmemPeer {
            vm_name: "removed".into(),
            bdf: "00:03.0".into(),
        },
        owner.clone(),
        owner.clone(),
    ];
    assert!(!validate_config(&cfg).valid);
    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(cfg.ivshmem_channels[0].peers, vec![owner]);
    assert_eq!(report.fixed_count, 2);
    assert!(report.actions.iter().any(|line| line.contains("removed")));
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 0);
}

#[test]
fn generated_names_cannot_capture_a_later_owner_or_a_dangling_peer() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].name.clear();
    cfg.vms[1].name = "vm-0-fixed".into();
    let ch = &mut cfg.ivshmem_channels[0];
    ch.name.clear();
    ch.peers[0].vm_name = "vm-0-fixed-1".into();
    ch.peers[1].vm_name = cfg.vms[1].name.clone();
    let kept = ch.peers[1].clone();
    let mut next_channel = ch.clone();
    next_channel.name = "ivshmem-ch0".into();
    next_channel.phys_addr += ch.size;
    next_channel.peers.clear();
    cfg.ivshmem_channels.push(next_channel.clone());

    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(cfg.vms[0].name, "vm-0-fixed-2");
    assert_eq!(cfg.vms[1].name, kept.vm_name);
    assert_eq!(cfg.ivshmem_channels[0].peers, vec![kept]);
    assert_eq!(cfg.ivshmem_channels[1], next_channel);
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 0);
}
