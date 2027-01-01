// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2027 Hyper-1 Project Contributors

use taichu_config::{
    auto_fix_config, format_bdf, parse_bdf, qemu_virt_preset, validate_config, HyperSystemConfig,
    PassthroughDevice, PciHostRange, PciPassthroughConfig,
};

fn assert_error(cfg: &HyperSystemConfig, code: &str, path: &str) {
    let report = validate_config(cfg);
    assert!(
        !report.valid
            && report
                .diagnostics
                .iter()
                .any(|d| d.code == code && d.path == path),
        "expected {code} at {path}, got {report:?}"
    );
}

fn assert_stable(cfg: &mut HyperSystemConfig) {
    let original = cfg.clone();
    let report = auto_fix_config(cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(report.fixed_count, 0, "{report:?}");
    assert_eq!(*cfg, original);
}

fn host(cfg_size: u64) -> PciHostRange {
    PciHostRange {
        bus_start: 16,
        bus_end: 31,
        cfg_base: 0xa000_0000,
        cfg_size,
        apb_base: 0,
        apb_size: 0,
        bar_spaces: vec![],
        bridge_bdfs: vec![],
    }
}

#[test]
fn ivshmem_bdf_needs_a_whole_function_page_in_the_virtual_ecam() {
    let mut cfg = qemu_virt_preset();
    let path = "ivshmem_channels[0].peers[0].bdf";
    cfg.ivshmem_channels[0].peers[0].bdf = "0f:1f.7".into();
    assert_stable(&mut cfg);

    cfg.ivshmem_channels[0].peers[0].bdf = "0x1000".into();
    assert_error(&cfg, "IVSHMEM_BDF_OUT_OF_RANGE", path);
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_stable(&mut cfg);

    // The physical bus range does not shift the guest's ECAM offsets.
    cfg.platform.pci_ranges.push(host(0x10_1fff));
    cfg.ivshmem_channels[0].peers[0].bdf = "01:00.0".into();
    assert_stable(&mut cfg);
    cfg.ivshmem_channels[0].peers[0].bdf = "01:00.1".into();
    assert_error(&cfg, "IVSHMEM_BDF_OUT_OF_RANGE", path);
    cfg.platform.pci_ranges[0].cfg_size += 1;
    assert_stable(&mut cfg);
}

#[test]
fn repairing_an_unreachable_bdf_preserves_other_assignments_and_exhaustion() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.pci_ranges.push(host(0x1000)); // Vpci spans at least one bus.
    let mut later = cfg.ivshmem_channels[0].clone();
    later.name = "later".into();
    later.phys_addr += later.size;
    later.peers[0].bdf = "00:01.0".into();
    later.peers.pop();
    cfg.ivshmem_channels.push(later.clone());
    cfg.ivshmem_channels[0].peers[0].bdf = "01:00.0".into();
    let report = auto_fix_config(&mut cfg);
    assert_eq!(report.fixed_count, 1, "{report:?}");
    assert_eq!(cfg.ivshmem_channels[1], later);
    assert_stable(&mut cfg);

    // Every slot on bus zero belongs to a PCI device. Do not steal a slot
    // or assign a doorbell endpoint outside the guest-visible ECAM.
    cfg.ivshmem_channels.pop();
    cfg.ivshmem_channels[0].peers[0].bdf = "01:00.0".into();
    cfg.vms[0].pci_devices = (0..256)
        .map(|i| PciPassthroughConfig {
            bdf: format_bdf(0x1000 + i),
            vbdf: Some(format_bdf(i)),
            description: "used".into(),
            iommu_stream_ids: vec![],
            irqs: vec![],
        })
        .collect();
    let original = cfg.clone();
    let report = auto_fix_config(&mut cfg);
    assert!(!report.validation_after.valid);
    assert_eq!(cfg, original);
    cfg.vms[0].pci_devices.pop();
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_eq!(parse_bdf(&cfg.ivshmem_channels[0].peers[0].bdf), Some(255));
    assert_stable(&mut cfg);
}

#[test]
fn repairing_early_pci_errors_preserves_later_devices_and_doorbells() {
    let mut cfg = qemu_virt_preset();
    let pci = |bdf: &str, vbdf: Option<&str>| PciPassthroughConfig {
        bdf: bdf.into(),
        vbdf: vbdf.map(str::to_owned),
        description: "port".into(),
        iommu_stream_ids: vec![],
        irqs: vec![],
    };
    let channels = cfg.ivshmem_channels.clone();
    cfg.vms[0].pci_devices = vec![
        pci("bad", Some("bad")),
        pci("01:00.0", Some("00:01.0")),
        pci("0x100", None),
    ];
    cfg.vms[1].pci_devices = vec![pci("00:01.0", None)];
    assert_error(&cfg, "BDF_INVALID", "vms[0].pci_devices[0].bdf");
    assert_error(&cfg, "BDF_INVALID", "vms[0].pci_devices[0].vbdf");
    assert_error(&cfg, "PCI_PHYS_BDF_CONFLICT", "vms[0].pci_devices[2].bdf");
    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(cfg.vms[0].pci_devices[1], pci("01:00.0", Some("00:01.0")));
    assert_eq!(cfg.vms[1].pci_devices[0], pci("00:01.0", None));
    assert_eq!(cfg.ivshmem_channels, channels);
    assert_stable(&mut cfg);
}

#[test]
fn guest_spi_conflicts_include_implicit_virtio_and_only_local_routing() {
    let mut cfg = qemu_virt_preset();
    let path = "vms[0].virtio_devices[0].irq";
    cfg.vms[0].virtio_devices[0].irq = None;
    cfg.vms[1].virtio_devices = cfg.vms[0].virtio_devices.clone();
    cfg.vms[1].virtio_devices[0].backend_path = "vm1.img".into();
    cfg.vms[1].extra_irqs.push(76);
    cfg.vms[0].virtio_devices[1].irq = Some(76);
    assert_stable(&mut cfg); // Guests may reuse interrupts, including another VM's physical SPI.

    cfg.vms[0].extra_irqs.push(72);
    assert_error(&cfg, "VIRTUAL_IRQ_CONFLICT", path);
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_eq!(cfg.vms[0].extra_irqs, vec![72]);
    assert_eq!(cfg.vms[1].virtio_devices[0].irq, None);
    assert_stable(&mut cfg);

    cfg.vms[0].passthrough_devices.push(PassthroughDevice {
        name: "sensor".into(),
        compatible: "example,sensor".into(),
        mmio_regions: vec![],
        irqs: vec![67],
        sys_reg_acls: vec![],
    });
    for irq in [67, cfg.platform.uart.irq, 90] {
        cfg.vms[0].virtio_devices[0].irq = Some(irq);
        assert_error(&cfg, "VIRTUAL_IRQ_CONFLICT", path);
        assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
        assert_stable(&mut cfg);
    }
    cfg.vms[0].virtual_pl011 = false;
    cfg.vms[0].virtio_devices[0].irq = Some(cfg.platform.uart.irq);
    assert_stable(&mut cfg);
}

#[test]
fn virtio_irq_repair_preserves_later_assignments_and_bounds() {
    let mut cfg = qemu_virt_preset();
    let first = "vms[0].virtio_devices[0].irq";
    cfg.vms[0].virtio_devices[1].irq = Some(32);
    for irq in [0, 31, cfg.platform.gic.max_spi_irq + 1, u32::MAX] {
        cfg.vms[0].virtio_devices[0].irq = Some(irq);
        assert_error(&cfg, "VIRTUAL_IRQ_OUT_OF_RANGE", first);
        assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
        assert_eq!(cfg.vms[0].virtio_devices[1].irq, Some(32));
        assert_stable(&mut cfg);
    }

    cfg.vms[0].virtio_devices[0].irq = Some(32);
    assert_error(&cfg, "VIRTUAL_IRQ_CONFLICT", "vms[0].virtio_devices[1].irq");
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_stable(&mut cfg);
}

#[test]
fn doorbell_spis_follow_mount_order_without_rewriting_fixed_hardware() {
    let mut cfg = qemu_virt_preset();
    let mut extra = cfg.ivshmem_channels[0].clone();
    extra.name = "only-dom0".into();
    extra.phys_addr += extra.size;
    extra.peers.pop();
    extra.peers[0].bdf = "00:03.0".into();
    cfg.ivshmem_channels.insert(0, extra);
    cfg.vms[1].extra_irqs.push(91);
    assert_stable(&mut cfg); // The second channel is VM1's first mount, so uses IRQ 90.
    cfg.vms[0].virtio_devices[0].irq = Some(91);
    assert_error(&cfg, "VIRTUAL_IRQ_CONFLICT", "vms[0].virtio_devices[0].irq");
    auto_fix_config(&mut cfg);
    assert_stable(&mut cfg);
    cfg.vms[1].extra_irqs[0] = 90;
    assert_error(&cfg, "VIRTUAL_IRQ_CONFLICT", "ivshmem_channels[1].peers[1]");
    let before = cfg.clone();
    assert!(!auto_fix_config(&mut cfg).validation_after.valid);
    assert_eq!(cfg, before);

    cfg.vms[1].extra_irqs.clear();
    cfg.platform.smmu = None;
    cfg.platform.gic.max_spi_irq = 90;
    assert_error(
        &cfg,
        "VIRTUAL_IRQ_OUT_OF_RANGE",
        "ivshmem_channels[1].peers[0]",
    );
    assert!(!auto_fix_config(&mut cfg).validation_after.valid);
    assert_eq!(cfg.platform.gic.max_spi_irq, 90);
}

#[test]
fn physical_irq_repair_never_steals_later_routes_or_invents_hardware() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].extra_irqs = vec![31, 32];
    cfg.vms[1].extra_irqs = vec![34];
    assert_eq!(auto_fix_config(&mut cfg).fixed_count, 1);
    assert_eq!(cfg.vms[0].extra_irqs, vec![35, 32]);
    assert_eq!(cfg.vms[1].extra_irqs, vec![34]);
    assert_stable(&mut cfg);

    cfg.platform.smmu = None;
    cfg.platform.gic.max_spi_irq = 91;
    cfg.vms[1].extra_irqs.clear();
    cfg.vms[0].extra_irqs = (32..90).filter(|i| *i != cfg.platform.uart.irq).collect();
    cfg.vms[0].extra_irqs.push(33);
    cfg.vms[0].virtio_devices.clear();
    // The first hole, 90, is already the doorbell in this VM.
    auto_fix_config(&mut cfg);
    assert_eq!(cfg.vms[0].extra_irqs.last(), Some(&91));
    assert_stable(&mut cfg);

    // A board with no compatible spare line needs manual intervention.
    cfg.vms[0].extra_irqs.push(31);
    let original = cfg.clone();
    let report = auto_fix_config(&mut cfg);
    assert!(!report.validation_after.valid);
    assert_eq!(cfg, original);
}

#[test]
fn scarce_spis_go_to_the_vm_with_fewer_available_lines_first() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.smmu = None;
    cfg.platform.gic.max_spi_irq = 90;
    cfg.ivshmem_channels[0].peers.remove(0);
    cfg.vms[0].virtio_devices.clear();
    cfg.vms[0].extra_irqs = (32..89).filter(|i| *i != cfg.platform.uart.irq).collect();
    cfg.vms[0].extra_irqs.push(33);
    cfg.vms[1].extra_irqs = vec![33];

    // Only VM1 has a doorbell, so only VM0 can accept an identity-routed SPI 90.
    let report = auto_fix_config(&mut cfg);
    assert!(report.validation_after.valid, "{report:?}");
    assert_eq!(cfg.vms[0].extra_irqs.last(), Some(&90));
    assert_eq!(cfg.vms[1].extra_irqs, vec![89]);
    assert_stable(&mut cfg);
}
