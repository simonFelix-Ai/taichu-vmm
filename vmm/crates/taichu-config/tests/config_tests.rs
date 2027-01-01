// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use taichu_config::{
    apply_scenario, atk_dlrk3588_preset, auto_fix_config, compile_dts_to_dtb, decode_h1cfg,
    encode_h1cfg, export_qemu_script, export_system_dts, export_vm_dts, list_board_presets,
    list_scenarios, preset_by_id, qemu_virt_preset, validate_config, ConfigError, HyperConfigBlob,
    IvshmemChannelConfig, IvshmemPeer, MemoryRegion, PassthroughDevice, PciPassthroughConfig,
    QemuLaunchOptions, Severity, SysRegAcl, H1CFG_FLAG_COMPACT_BIN, H1CFG_HEADER_LEN, H1CFG_MAGIC,
    H1CFG_VERSION,
};

#[test]
fn tested_board_presets_validate_cleanly() {
    let presets = list_board_presets();
    assert_eq!(
        presets.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
        ["qemu-virt", "atk-dlrk3588"]
    );

    for info in &presets {
        let cfg =
            preset_by_id(&info.id).unwrap_or_else(|| panic!("preset '{}' should exist", info.id));
        let report = validate_config(&cfg);
        assert!(
            report.is_valid(),
            "preset '{}' failed validation: {:?}",
            info.id,
            report.diagnostics
        );
        assert_eq!(report.error_count(), 0);
    }
}

#[test]
fn validator_catches_pa_overlap_between_vms_and_hypervisor() {
    let mut cfg = qemu_virt_preset();
    // Overlap VM1 PA with VM0 PA [0x5000_0000..0x9000_0000)
    cfg.vms[1].memory[0].host_pa = 0x6000_0000;
    let report = validate_config(&cfg);
    assert!(!report.is_valid());
    assert!(report.diagnostics.iter().any(|d| d.code == "PA_OVERLAP"));

    // Overlap VM0 PA with hypervisor reserved RAM [0x4020_0000..0x4400_0000)
    let mut cfg2 = qemu_virt_preset();
    cfg2.vms[0].memory[0] = MemoryRegion::ram("overlap-hyp", 0x4100_0000, 0x0100_0000);
    let report2 = validate_config(&cfg2);
    assert!(!report2.is_valid());
    assert!(report2.diagnostics.iter().any(|d| d.code == "PA_OVERLAP"));
}

#[test]
fn validator_catches_ipa_overlap_and_4k_alignment_errors() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].memory.push(MemoryRegion {
        name: "bad-ipa".into(),
        guest_ipa: 0x5010_0000, // overlaps dom0-ram guest_ipa [0x5000_0000..0x9000_0000)
        host_pa: 0xa000_0000,   // distinct PA
        size: 0x1000,
        attr: taichu_config::MemAttr::NormalWriteBack,
        read_only: false,
    });
    let report = validate_config(&cfg);
    assert!(!report.is_valid());
    assert!(report.diagnostics.iter().any(|d| d.code == "IPA_OVERLAP"));

    // 4KB misalignment (< 4KB size and unaligned start)
    let mut cfg2 = qemu_virt_preset();
    cfg2.vms[0].memory[0].size = 2048;
    cfg2.vms[0].memory[0].host_pa = 0x5000_0100;
    let report2 = validate_config(&cfg2);
    assert!(!report2.is_valid());
    assert!(report2
        .diagnostics
        .iter()
        .any(|d| d.code == "MEM_UNALIGNED_4K"));
}

#[test]
fn validator_catches_cpu_core_conflicts_and_affinity_errors() {
    // Core conflict across VMs
    let mut cfg = qemu_virt_preset();
    cfg.vms[1].vcpu_affinity = vec![1, 2]; // core 1 owned by dom0-linux
    let report = validate_config(&cfg);
    assert!(!report.is_valid());
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "CPU_CORE_CONFLICT"));

    // Out-of-range core ID & vcpu_count mismatch
    let mut cfg2 = qemu_virt_preset();
    cfg2.vms[1].vcpu_affinity = vec![99]; // only 4 cores & mismatch vcpu_count=2
    let report2 = validate_config(&cfg2);
    assert!(!report2.is_valid());
    assert!(report2
        .diagnostics
        .iter()
        .any(|d| d.code == "CPU_CORE_OUT_OF_RANGE"));
    assert!(report2
        .diagnostics
        .iter()
        .any(|d| d.code == "CPU_AFFINITY_COUNT_MISMATCH"));
}

fn config_with_test_devices() -> taichu_config::HyperSystemConfig {
    let mut cfg = atk_dlrk3588_preset();
    cfg.vms[0].passthrough_devices.push(PassthroughDevice {
        name: "test-mmio".into(),
        compatible: "hyper1,test-mmio".into(),
        mmio_regions: vec![MemoryRegion::mmio("test-mmio", 0xf000_0000, 0x1000)],
        irqs: vec![51, 59],
        sys_reg_acls: Vec::new(),
    });
    cfg
}

#[test]
fn validator_catches_irq_and_mmio_overlaps() {
    let mut cfg = config_with_test_devices();
    // Add duplicate MMIO & IRQ to VM1 that VM0 already owns (test device @ 0xf000_0000, IRQ 51)
    cfg.vms[1].passthrough_devices.push(PassthroughDevice {
        name: "duplicate-mmio".into(),
        compatible: "hyper1,test-mmio".into(),
        mmio_regions: vec![MemoryRegion::mmio("duplicate-mmio", 0xf000_0000, 0x1000)],
        irqs: vec![51, 15], // IRQ 51 conflicts, IRQ 15 is < 32 SPI
        sys_reg_acls: vec![],
    });
    let report = validate_config(&cfg);
    assert!(!report.is_valid());
    assert!(report.diagnostics.iter().any(|d| d.code == "MMIO_OVERLAP"));
    assert!(report.diagnostics.iter().any(|d| d.code == "IRQ_CONFLICT"));
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "IRQ_OUT_OF_RANGE"));
}

#[test]
fn validator_catches_ivshmem_bdf_and_cru_acl_errors() {
    let mut cfg = qemu_virt_preset();
    // Duplicate IVSHMEM channel name & BDF collision with PCI device
    let mut dup = cfg.ivshmem_channels[0].clone();
    cfg.ivshmem_channels.push(dup.clone());
    dup.name = "ivshmem-ipc1".into();
    cfg.ivshmem_channels.push(dup);
    cfg.vms[0].pci_devices.push(PciPassthroughConfig {
        bdf: "00:02.0".into(),
        vbdf: None,
        description: "colliding-pci".into(),
        iommu_stream_ids: vec![],
        irqs: vec![],
    });

    // Invalid CRU/PMUCRU ACL masks
    cfg.default_sys_reg_acl.push(SysRegAcl {
        name: "BAD_CRU".into(),
        reg_addr: 0xFDD2_0302, // unaligned
        write_mask: 0x0000_00FF,
        set_only_mask: 0x0000_0F01, // bit 0 overlaps clear_only_mask; bits 8..11 outside write_mask
        clear_only_mask: 0x0000_0001,
        cache_value: 0,
    });

    let report = validate_config(&cfg);
    assert!(!report.is_valid());
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "IVSHMEM_DUPLICATE_NAME"));
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "IVSHMEM_BDF_COLLISION"));
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "ACL_UNALIGNED_REG_ADDR"));
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "ACL_CONFLICTING_HL_MASKS"));
    assert!(report
        .diagnostics
        .iter()
        .any(|d| d.code == "ACL_MASK_OUTSIDE_WRITE_MASK"));
}

#[test]
fn h1cfg_binary_codec_roundtrip_and_crc_corruption_rejection() {
    let cfg = atk_dlrk3588_preset();
    let blob = encode_h1cfg(&cfg).expect("encode_h1cfg should succeed");
    assert!(blob.len() > H1CFG_HEADER_LEN);

    let header = HyperConfigBlob::parse_header(&blob).expect("header should parse");
    assert_eq!(header.magic, H1CFG_MAGIC);
    assert_eq!(header.version, H1CFG_VERSION);
    assert_eq!(header.payload_len as usize, blob.len() - H1CFG_HEADER_LEN);

    let decoded = decode_h1cfg(&blob).expect("decode_h1cfg should succeed");
    assert_eq!(decoded, cfg);

    // Corrupt a payload byte -> must fail CRC32
    let mut bad_payload = blob.clone();
    let last = bad_payload.len() - 1;
    bad_payload[last] ^= 0x55;
    assert!(matches!(
        decode_h1cfg(&bad_payload),
        Err(ConfigError::CrcMismatch { .. })
    ));

    // Corrupt a header flag byte -> must fail CRC32
    let mut bad_flag = blob.clone();
    bad_flag[6] ^= 0x01;
    assert!(matches!(
        decode_h1cfg(&bad_flag),
        Err(ConfigError::CrcMismatch { .. })
    ));

    // Corrupt magic -> must fail InvalidMagic
    let mut bad_magic = blob.clone();
    bad_magic[0] = b'X';
    assert_eq!(decode_h1cfg(&bad_magic), Err(ConfigError::InvalidMagic));

    // Truncated -> must fail TruncatedBlob
    assert_eq!(
        decode_h1cfg(&blob[..H1CFG_HEADER_LEN + 4]),
        Err(ConfigError::TruncatedBlob)
    );
}

#[test]
fn dts_does_not_assign_spi_zero_to_a_polling_uart() {
    let mut cfg = qemu_virt_preset();
    for irq in [0, 32, 33] {
        cfg.platform.uart.irq = irq;
        let dts = export_system_dts(&cfg);
        let (_, uart) = dts.split_once("hyper-console@").unwrap();
        let (uart, _) = uart.split_once("};").unwrap();
        if irq == 0 {
            assert!(!uart.contains("interrupts"), "{uart}");
        } else {
            assert!(uart.contains(&format!("interrupts = <0 0x{:x} 4>;", irq - 32)));
        }
    }
}

#[test]
fn device_tree_strings_keep_their_utf8_bytes_after_dtc() {
    let mut cfg = qemu_virt_preset();
    let label = "test\u{85}abc\u{1f}abc 设备\\\"";
    cfg.ivshmem_channels[0].name = label.into();
    cfg.vms[0].os_images.bootargs = label.into();
    let expected = format!("{label}\0");
    for dts in [
        export_system_dts(&cfg),
        export_vm_dts(&cfg, &cfg.vms[0].name).unwrap(),
    ] {
        let dtb = compile_dts_to_dtb(&dts).unwrap();
        assert!(dtb
            .windows(expected.len())
            .any(|s| s == expected.as_bytes()));
    }
}

#[test]
fn dts_generation_and_live_dtc_compilation() {
    for info in list_board_presets() {
        let cfg = preset_by_id(&info.id).unwrap();
        let sys_dts = export_system_dts(&cfg);
        assert!(sys_dts.contains("/dts-v1/;"));
        assert!(sys_dts.contains("cpus {"));
        assert!(sys_dts.contains("memory {"));
        assert!(sys_dts.contains("hypervisor {"));

        let sys_dtb = compile_dts_to_dtb(&sys_dts)
            .unwrap_or_else(|e| panic!("system DTS for '{}' failed dtc: {e}", info.id));
        assert_eq!(&sys_dtb[..4], &[0xd0, 0x0d, 0xfe, 0xed]);

        for vm in &cfg.vms {
            let vm_dts = export_vm_dts(&cfg, &vm.name).unwrap();
            assert!(vm_dts.contains("vm {"));
            let vm_dtb = compile_dts_to_dtb(&vm_dts).unwrap_or_else(|e| {
                panic!("VM '{}' DTS on '{}' failed dtc: {e}", vm.name, info.id)
            });
            assert_eq!(&vm_dtb[..4], &[0xd0, 0x0d, 0xfe, 0xed]);
        }
    }

    // Verify IVSHMEM & VirtIO & pass_through paths exist in QEMU and a synthetic passthrough fixture
    let q_dts = export_system_dts(&qemu_virt_preset());
    assert!(q_dts.contains("ivshmem {"));
    let q_vm0_dts = export_vm_dts(&qemu_virt_preset(), "dom0-linux").unwrap();
    assert!(q_vm0_dts.contains("virtio {"));
    let rk_vm0_dts = export_vm_dts(&config_with_test_devices(), "dom0-linux").unwrap();
    assert!(rk_vm0_dts.contains("pass_through {"));
}

#[test]
fn qemu_script_exporter_produces_expected_artifact() {
    let mut cfg = qemu_virt_preset();
    let script = export_qemu_script(&cfg, &QemuLaunchOptions::default());
    assert!(script.contains("#!/usr/bin/env bash"));
    assert!(script.contains("qemu-system-aarch64"));
    assert!(script.contains("gic-version=3,iommu=smmuv3,virtualization=true"));
    assert!(script.contains("system.h1cfg"));
    assert!(script.contains("Missing nand_flash.img"));
    assert!(script.contains("BASH_SOURCE[0]"));
    let no_dtb = QemuLaunchOptions {
        dtb_path: String::new(),
        ..Default::default()
    };
    assert!(!export_qemu_script(&cfg, &no_dtb).contains("-dtb "));
    // The QEMU boot ROM and a raw DTB loader cannot both occupy 0x4000_0000.
    assert!(script.contains("-dtb 'system.dtb'"));
    assert!(!script.contains("loader,file=system.dtb"));
    assert!(!script.contains("-kernel "));
    assert_eq!(script.matches("loader,file=taichu-kernel.bin").count(), 1);
    assert!(script.contains("loader,file=taichu-kernel.bin,addr=0x40200000,cpu-num=0"));
    assert_eq!(cfg.boot_metadata.load_addr, 0x4020_0000);

    // Verify no Info-level false errors exist on valid presets
    let report = validate_config(&cfg);
    assert_eq!(report.count(Severity::Error), 0);

    for (load, expected) in [(0, "0x40200000"), (0x4080_0000, "0x40800000")] {
        cfg.boot_metadata.load_addr = load;
        let opts = QemuLaunchOptions {
            hypervisor_bin: "vmm, test.elf".into(),
            dtb_path: "boot tree,1.dtb".into(),
            ..Default::default()
        };
        let custom = export_qemu_script(&cfg, &opts);
        assert!(custom.contains("-dtb 'boot tree,1.dtb'"));
        assert!(custom.contains(&format!(
            "'loader,file=vmm,, test.elf,addr={expected},cpu-num=0'"
        )));
    }
    cfg.platform.ram_regions[0].size = (512 << 20) + 4096;
    assert!(export_qemu_script(&cfg, &Default::default()).contains("-m 513M"));
}

#[test]
fn qemu_memory_includes_holes_below_the_last_guest_bank() {
    let mut cfg = taichu_config::qemu_dual_os_preset();
    cfg.platform.ram_regions = vec![
        MemoryRegion::ram("low", 0x4000_0000, 0x3020_0000),
        MemoryRegion::ram("high", 0x7200_0000, 0x0800_0000),
    ];
    assert!(validate_config(&cfg).valid);
    let script = export_qemu_script(&cfg, &QemuLaunchOptions::default());
    assert!(script.contains("-m 928M"), "{script}");
    assert!(script.contains("loader,file=guest-images/freertos.bin"));
    cfg.platform.ram_regions.reverse();
    assert_eq!(
        script,
        export_qemu_script(&cfg, &QemuLaunchOptions::default())
    );
}

#[test]
fn qemu_backends_are_unique_even_with_guest_local_device_names() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[0].virtio_devices[0].name = "0 根磁盘".into();
    cfg.vms[1].virtio_devices = cfg.vms[0].virtio_devices.clone();
    cfg.vms[1].virtio_devices[0].backend_path = "second, disk.img".into();
    cfg.vms[1].virtio_devices[1].mac_addr = None;
    assert!(validate_config(&cfg).valid);

    let script = export_qemu_script(&cfg, &Default::default());
    for (index, file) in ["nand_flash.img", "second,, disk.img"].iter().enumerate() {
        assert!(script.contains(&format!("file={file},format=raw,id=vm{index}-dev0'")));
        assert!(script.contains(&format!("virtio-blk-device,drive=vm{index}-dev0'")));
        assert!(script.contains(&format!("user,id=vm{index}-dev1'")));
    }
    assert!(script.contains("virtio-net-device,netdev=vm0-dev1,mac=52:54:aa:bb:cc:dd'"));
    assert!(script.contains("virtio-net-device,netdev=vm1-dev1'"));
}

#[test]
fn qemu_writable_disks_must_be_distinct_and_are_never_renamed_by_autofix() {
    let mut cfg = qemu_virt_preset();
    cfg.vms[1].virtio_devices = cfg.vms[0].virtio_devices.clone();
    cfg.vms[0].virtio_devices[0].backend_path = "dir/disk.img".into();
    for path in [
        "dir/disk.img",
        "./dir//./disk.img",
        "dir/temp/../disk.img",
        "file:./dir/disk.img",
        "",
        ".",
        "file:",
        "file:..",
        r#"json:{"driver":"file","filename":"disk.img"}"#,
        "disk.img/",
        "disk.img/.",
        "disk\0.img",
    ] {
        cfg.vms[1].virtio_devices[0].backend_path = path.into();
        let before = cfg.clone();
        let report = auto_fix_config(&mut cfg).validation_after;
        assert_eq!(cfg, before);
        assert!(!report.valid);
        assert_eq!(report.diagnostics.len(), 1);
        let diag = &report.diagnostics[0];
        let code = if path.contains("dir") {
            "QEMU_DISK_CONFLICT"
        } else {
            "QEMU_DISK_PATH_INVALID"
        };
        assert_eq!(diag.code, code, "{path}");
        assert_eq!(diag.path, "vms[1].virtio_devices[0].backend_path");
        if code == "QEMU_DISK_PATH_INVALID" {
            let script = export_qemu_script(&cfg, &Default::default());
            assert!(!script.contains("exec "), "{path}");
            assert!(script.ends_with("exit 1\n"));
        }
    }
    for path in [
        "/dir/disk.img",
        "../dir/disk.img",
        "./file:dir/disk.img",
        "./json:disk.img",
    ] {
        cfg.vms[1].virtio_devices[0].backend_path = path.into();
        assert!(validate_config(&cfg).valid, "{path}");
    }
    cfg.vms[0].virtio_devices[0].backend_path = "/dir/disk.img".into();
    cfg.vms[1].virtio_devices[0].backend_path = "file:/../dir/disk.img".into();
    assert!(!validate_config(&cfg).valid);
}

#[test]
fn kernel_presets_include_the_virtual_register_exactly_once() {
    for id in ["qemu-smoke", "qemu-dual", "rk3588-dual"] {
        let cfg = preset_by_id(id).unwrap();
        assert!(validate_config(&cfg).valid, "{id}");
        let [acl] = cfg.default_sys_reg_acl.as_slice() else {
            panic!("expected one virtual register for {id}");
        };
        assert_eq!((acl.reg_addr, acl.write_mask), (0x0906_0000, 0xffff));
    }
    // Board templates let users define a different Vsyscfg window.
    for id in ["qemu-virt", "atk-dlrk3588"] {
        assert!(preset_by_id(id).unwrap().default_sys_reg_acl.is_empty());
    }
}

#[test]
fn qemu_dual_launcher_includes_the_four_guest_payloads_at_their_load_addresses() {
    let mut cfg = taichu_config::qemu_dual_os_preset();
    assert_eq!(taichu_config::preset_by_id("qemu-dual"), Some(cfg.clone()));
    let opts = QemuLaunchOptions::default();
    for dtb in [0x5400_0000, 0x5400_1000] {
        cfg.vms[0].os_images.dtb_load_pa = dtb;
        cfg.vms[0].os_images.dtb_entry_ipa = dtb;
        let script = export_qemu_script(&cfg, &opts);
        assert_eq!(script.matches("loader,file=guest-images/").count(), 4);
        for (file, addr) in [
            ("Image", 0x5020_0000),
            ("linux-guest-auto.dtb", dtb),
            ("initramfs.cpio.gz", 0x5500_0000),
            ("freertos.bin", 0x7200_0000),
        ] {
            assert!(script.contains(&format!(
                "'loader,file=guest-images/{file},addr=0x{addr:x},force-raw=on'"
            )));
        }
    }
    for other in [
        qemu_virt_preset(),
        taichu_config::presets::qemu_smoke_preset(),
        taichu_config::atk_dlrk3588_preset(),
    ] {
        assert!(!export_qemu_script(&other, &opts).contains("guest-images/"));
    }
}

#[test]
fn all_presets_compact_binary_h1cfg_roundtrip_and_tamper_rejection() {
    for info in list_board_presets() {
        let cfg = preset_by_id(&info.id).unwrap();

        let compact = encode_h1cfg(&cfg).expect("compact encode");
        let hdr_c = HyperConfigBlob::parse_header(&compact).unwrap();
        assert_eq!(hdr_c.flags, H1CFG_FLAG_COMPACT_BIN);
        assert_eq!(decode_h1cfg(&compact).unwrap(), cfg);

        // Tampering compact payload must trigger CrcMismatch
        let mut tampered = compact.clone();
        tampered[H1CFG_HEADER_LEN] ^= 0x80;
        assert!(matches!(
            decode_h1cfg(&tampered),
            Err(ConfigError::CrcMismatch { .. })
        ));
    }
}

#[test]
fn all_industry_scenarios_validate_on_tested_board_presets() {
    let scenarios = list_scenarios();
    let boards = list_board_presets();
    assert_eq!(scenarios.len(), 4);
    assert_eq!(boards.len(), 2);

    for sc in scenarios {
        assert!(!sc.name_zh.is_empty());
        assert!(!sc.summary_zh.is_empty());
        for b in &boards {
            let cfg = apply_scenario(sc.id, &b.id)
                .unwrap_or_else(|e| panic!("apply_scenario({}, {}) failed: {e}", sc.id, b.id));
            assert_eq!(cfg.vms.len(), 2);
            let rep = validate_config(&cfg);
            assert!(
                rep.is_valid(),
                "scenario '{}' on board '{}' failed validation: {:?}",
                sc.id,
                b.id,
                rep.diagnostics
            );
            assert_eq!(rep.error_count(), 0);
        }
    }

    assert!(matches!(
        apply_scenario("nonexistent-scenario", "qemu-virt"),
        Err(ConfigError::UnknownScenario(_))
    ));
    assert!(matches!(
        apply_scenario("auto-cockpit-adas", "nonexistent-board"),
        Err(ConfigError::UnknownPreset(_))
    ));
}

#[test]
fn auto_fix_resolves_multi_conflict_config_to_zero_errors() {
    let mut cfg = config_with_test_devices();

    // 1. Introduce 4KB misalignment on VM0 RAM & PA overlap with hypervisor RAM
    cfg.vms[0].memory[0].host_pa = 0x4020_0100;
    cfg.vms[0].memory[0].size = 0x0400_0100;

    // 2. Introduce PA overlap between VM1 and VM0 + intra-VM IPA overlap
    cfg.vms[1].memory.push(MemoryRegion {
        name: "overlap-ipa-ram".into(),
        guest_ipa: 0x7200_0000, // collides with vm1-ram
        host_pa: 0x7200_0000,   // collides with vm1-ram
        size: 0x0010_0000,
        attr: taichu_config::MemAttr::NormalWriteBack,
        read_only: false,
    });

    // 3. Introduce CPU core conflict + vcpu_count mismatch + out-of-range core
    cfg.vms[1].vcpu_affinity = vec![0, 99, 1]; // vcpu_count is 2, cores 0 & 1 owned by VM0, 99 invalid

    // 4. Introduce MMIO overlap + physical IRQ conflict + invalid <32 SPI IRQ
    cfg.vms[1].passthrough_devices.push(PassthroughDevice {
        name: "bad-mmio".into(),
        compatible: "hyper1,test-mmio".into(),
        mmio_regions: vec![MemoryRegion::mmio("duplicate-mmio", 0xf000_0000, 0x1000)],
        irqs: vec![51, 12], // 51 collides with VM0 test device, 12 < 32
        sys_reg_acls: vec![],
    });

    // 5. Introduce duplicate IVSHMEM channel names + unknown VM + BDF collision + PCI BDF collision
    cfg.vms[0].pci_devices.push(PciPassthroughConfig {
        bdf: "00:02.0".into(),
        vbdf: None,
        description: "pci0".into(),
        iommu_stream_ids: vec![],
        irqs: vec![59], // collides with VM0 test device
    });
    cfg.ivshmem_channels.push(IvshmemChannelConfig {
        name: "dup-ipc".into(),
        phys_addr: 0x4020_0300, // unaligned & overlaps VM0 RAM
        size: 0x1800,           // unaligned
        peers: vec![
            IvshmemPeer {
                vm_name: "dom0-linux".into(),
                bdf: "00:02.0".into(), // collides with pci0
            },
            IvshmemPeer {
                vm_name: "ghost-vm".into(),
                bdf: "00:02.0".into(),
            },
        ],
    });
    cfg.ivshmem_channels.push(IvshmemChannelConfig {
        name: "dup-ipc".into(),
        phys_addr: 0,
        size: 0x2000,
        peers: vec![
            IvshmemPeer {
                vm_name: "dom0-linux".into(),
                bdf: "00:02.0".into(),
            },
            IvshmemPeer {
                vm_name: "freertos-vm1".into(),
                bdf: "00:02.0".into(),
            },
        ],
    });

    // 6. Introduce invalid CRU/PMUCRU ACL masks
    cfg.default_sys_reg_acl.push(SysRegAcl {
        name: "BROKEN_CRU".into(),
        reg_addr: 0xFDD2_0302,
        write_mask: 0x0000_00FF,
        set_only_mask: 0x0000_0F01,
        clear_only_mask: 0x0000_0001,
        cache_value: 0,
    });

    let before = validate_config(&cfg);
    assert!(!before.is_valid());
    assert!(before.error_count() >= 10);

    let fix_report = auto_fix_config(&mut cfg);
    assert!(fix_report.fixed_count > 0);
    assert!(!fix_report.actions.is_empty());
    assert!(
        fix_report.validation_after.is_valid(),
        "config should validate cleanly after auto_fix_config, remaining diagnostics: {:?}",
        fix_report.validation_after.diagnostics
    );
    assert_eq!(fix_report.validation_after.error_count(), 0);
}

#[test]
fn validator_catches_integer_overflows_and_zero_sizes() {
    let mut cfg = qemu_virt_preset();
    // VM RAM PA + IPA overflow
    cfg.vms[0].memory.push(MemoryRegion {
        name: "ovf-pa".into(),
        guest_ipa: 0x2_0000_0000,
        host_pa: u64::MAX - 0x0FFF,
        size: 0x2000,
        attr: taichu_config::MemAttr::NormalWriteBack,
        read_only: false,
    });
    cfg.vms[0].memory.push(MemoryRegion {
        name: "ovf-ipa".into(),
        guest_ipa: u64::MAX - 0x0FFF,
        host_pa: 0x2_1000_0000,
        size: 0x2000,
        attr: taichu_config::MemAttr::NormalWriteBack,
        read_only: false,
    });
    cfg.vms[0]
        .memory
        .push(MemoryRegion::ram("zero-ram", 0x2_2000_0000, 0));
    // IVSHMEM PA overflow
    cfg.ivshmem_channels.push(IvshmemChannelConfig {
        name: "ovf-shm".into(),
        phys_addr: u64::MAX - 0x0FFF,
        size: 0x2000,
        peers: vec![
            IvshmemPeer {
                vm_name: "dom0-linux".into(),
                bdf: "00:05.0".into(),
            },
            IvshmemPeer {
                vm_name: "rtos-vm1".into(),
                bdf: "00:05.0".into(),
            },
        ],
    });
    // Platform RAM, GIC, UART, SMMU, vdev_bus overflows
    cfg.platform
        .ram_regions
        .push(MemoryRegion::ram("ovf-plat", u64::MAX - 0x0FFF, 0x4000));
    cfg.platform
        .ram_regions
        .push(MemoryRegion::ram("zero-plat", 0x3_0000_0000, 0));
    cfg.platform.gic.gits_base = u64::MAX - 0x0FFF;
    cfg.platform.gic.gits_size = 0x2000;
    cfg.platform.uart.base_addr = u64::MAX - 0x0FFF;
    cfg.platform.uart.size = 0x2000;
    cfg.platform.smmu.as_mut().unwrap().base_addr = u64::MAX - 0x0FFF;
    cfg.platform.smmu.as_mut().unwrap().size = 0x2000;
    cfg.platform.vdev_bus_base = u64::MAX - 0x0FFF;
    cfg.platform.vdev_bus_size = 0x2000;

    let report = validate_config(&cfg);
    assert!(!report.is_valid());
    for expected in [
        "MEM_PA_OVERFLOW",
        "MEM_IPA_OVERFLOW",
        "MEM_ZERO_SIZE",
        "IVSHMEM_PA_OVERFLOW",
        "PLAT_RAM_PA_OVERFLOW",
        "PLAT_RAM_ZERO_SIZE",
        "GIC_RANGE_OVERFLOW",
        "UART_RANGE_OVERFLOW",
        "SMMU_RANGE_OVERFLOW",
        "VDEV_BUS_OVERFLOW",
    ] {
        assert!(
            report.diagnostics.iter().any(|d| d.code == expected),
            "expected diagnostic {expected}, got: {:?}",
            report.diagnostics
        );
    }
}

#[test]
fn validator_handles_high_cpu_ids_and_shared_exclusive_upgrade() {
    // 1. Valid high-core platform (160 cores, affinity >= 64 and >= 128) must not panic or error.
    let mut cfg = qemu_virt_preset();
    cfg.platform.cpu_count = 160;
    cfg.platform.cpu_mpidrs = (0..160).collect();
    cfg.vms[0].vcpu_count = 3;
    cfg.vms[0].vcpu_affinity = vec![64, 127, 128];
    cfg.vms[1].vcpu_count = 2;
    cfg.vms[1].vcpu_affinity = vec![65, 159];
    let rep_ok = validate_config(&cfg);
    assert!(
        rep_ok.is_valid(),
        "high-core config should be valid: {:?}",
        rep_ok.diagnostics
    );

    // 2. Duplicate core inside same VM at core >= 128 must emit CPU_DUPLICATE_IN_VM (not self CPU_CORE_CONFLICT).
    let mut cfg_dup = cfg.clone();
    cfg_dup.vms[0].vcpu_affinity = vec![64, 140, 140];
    let rep_dup = validate_config(&cfg_dup);
    assert!(rep_dup
        .diagnostics
        .iter()
        .any(|d| d.code == "CPU_DUPLICATE_IN_VM"));
    assert!(!rep_dup
        .diagnostics
        .iter()
        .any(|d| d.code == "CPU_CORE_CONFLICT"));

    // 3. VM0 (shared) + VM1 (exclusive) + VM2 (shared) on same core must flag BOTH VM1 and VM2.
    let mut cfg_excl = qemu_virt_preset();
    cfg_excl.vms[0].exclusive_cpus = false;
    cfg_excl.vms[0].vcpu_count = 1;
    cfg_excl.vms[0].vcpu_affinity = vec![0];
    cfg_excl.vms[1].exclusive_cpus = true;
    cfg_excl.vms[1].vcpu_count = 1;
    cfg_excl.vms[1].vcpu_affinity = vec![0];
    let mut vm2 = cfg_excl.vms[0].clone();
    vm2.id = 2;
    vm2.name = "vm2-shared".into();
    vm2.exclusive_cpus = false;
    vm2.memory = vec![MemoryRegion::ram("vm2-ram", 0xa000_0000, 0x0400_0000)];
    cfg_excl.vms.push(vm2);

    let rep_excl = validate_config(&cfg_excl);
    let conflicts: Vec<_> = rep_excl
        .diagnostics
        .iter()
        .filter(|d| d.code == "CPU_CORE_CONFLICT")
        .collect();
    assert_eq!(
        conflicts.len(),
        2,
        "expected conflicts for both VM1 and VM2, got: {:?}",
        conflicts
    );
}

#[test]
fn validator_catches_duplicate_vm_identity_physical_pci_bdf_and_ivshmem_endpoints() {
    let mut cfg = qemu_virt_preset();
    // Same physical PCI BDF passed through to two different VMs with distinct virtual BDFs
    cfg.vms[0].pci_devices.push(PciPassthroughConfig {
        bdf: "01:00.0".into(),
        vbdf: Some("00:04.0".into()),
        description: "nic-vm0".into(),
        iommu_stream_ids: vec![],
        irqs: vec![],
    });
    cfg.vms[1].pci_devices.push(PciPassthroughConfig {
        bdf: "01:00.0".into(),
        vbdf: Some("00:05.0".into()),
        description: "nic-vm1".into(),
        iommu_stream_ids: vec![],
        irqs: vec![],
    });
    // Invalid physical BDF even though vbdf is valid
    cfg.vms[1].pci_devices.push(PciPassthroughConfig {
        bdf: "+01:00.0".into(),
        vbdf: Some("00:06.0".into()),
        description: "bad-phys-bdf".into(),
        iommu_stream_ids: vec![],
        irqs: vec![],
    });
    // Duplicate peer VM in same IVSHMEM channel (even with distinct BDFs)
    cfg.ivshmem_channels.push(IvshmemChannelConfig {
        name: "self-ipc".into(),
        phys_addr: 0x9040_0000,
        size: 0x0010_0000,
        peers: vec![
            IvshmemPeer {
                vm_name: "dom0-linux".into(),
                bdf: "00:07.0".into(),
            },
            IvshmemPeer {
                vm_name: "dom0-linux".into(),
                bdf: "00:08.0".into(),
            },
        ],
    });
    // Duplicate VM ID (> 128) and duplicate VM name
    let mut dup_vm = cfg.vms[1].clone();
    dup_vm.id = 200;
    cfg.vms[1].id = 200;
    dup_vm.vcpu_affinity = vec![];
    dup_vm.vcpu_count = 0;
    dup_vm.memory.clear();
    dup_vm.pci_devices.clear();
    cfg.vms.push(dup_vm);

    let rep = validate_config(&cfg);
    assert!(!rep.is_valid());
    for expected in [
        "PCI_PHYS_BDF_CONFLICT",
        "BDF_INVALID",
        "IVSHMEM_DUPLICATE_PEER_VM",
        "VM_DUPLICATE_NAME",
        "VM_DUPLICATE_ID",
    ] {
        assert!(
            rep.diagnostics.iter().any(|d| d.code == expected),
            "expected {expected}, got: {:?}",
            rep.diagnostics
        );
    }
    assert_eq!(taichu_config::parse_bdf("+00:02.0"), None);
    assert_eq!(taichu_config::parse_bdf("0x+0010"), None);
}

#[test]
fn validator_enforces_gic_ppi_and_spi_irq_bounds() {
    let mut cfg = qemu_virt_preset();
    cfg.platform.gic.maintenance_irq = 15; // SGI, not PPI
    cfg.platform.timer.virt = 32; // SPI, not PPI
    cfg.platform.uart.irq = 10; // SGI, not SPI
    cfg.platform.smmu.as_mut().unwrap().irqs = vec![106, 106, 1020]; // duplicate + > max

    let rep = validate_config(&cfg);
    assert!(!rep.is_valid());
    for expected in [
        "GIC_INVALID_PPI_IRQ",
        "TIMER_INVALID_PPI_IRQ",
        "IRQ_OUT_OF_RANGE",
        "IRQ_CONFLICT",
    ] {
        assert!(
            rep.diagnostics.iter().any(|d| d.code == expected),
            "expected {expected}, got: {:?}",
            rep.diagnostics
        );
    }
}

#[test]
fn auto_fix_handles_pathological_overflow_and_exhaustion_inputs() {
    let mut cfg = qemu_virt_preset();
    // Pathological platform settings
    cfg.platform.cpu_count = 0;
    cfg.platform.gic.gicd_base = 0;
    cfg.platform.gic.gicr_base = 0;
    cfg.platform.gic.max_spi_irq = 10;
    cfg.platform.gic.maintenance_irq = 0;
    cfg.platform.timer.hyp = 99;
    cfg.platform.uart.irq = 12;
    cfg.platform.smmu.as_mut().unwrap().irqs = vec![15, 106, 106, 2000];
    cfg.platform.vdev_bus_base = u64::MAX - 0x10;
    cfg.platform.vdev_bus_size = 0x2000;

    // Overlapping & overflowing hypervisor reserved RAM
    cfg.hypervisor_reserved_ram
        .push(MemoryRegion::ram("hyp-dup", 0x4020_0000, u64::MAX - 0x100));

    // Pathological VM naming collision trap ("vm-2-fixed", "vm-2-2", "") + huge vcpu_count
    cfg.vms[0].name = "vm-2-fixed".into();
    cfg.vms[0].vcpu_count = 1_000_000;
    cfg.vms[0].memory[0].host_pa = u64::MAX - 10;
    cfg.vms[0].memory[0].size = u64::MAX - 5;
    cfg.vms[0].pci_devices.push(PciPassthroughConfig {
        bdf: "01:00.0".into(),
        vbdf: Some("bad".into()),
        description: "p0".into(),
        iommu_stream_ids: vec![],
        irqs: vec![1, 50, 50],
    });
    cfg.vms[1].name = "vm-2-2".into();
    cfg.vms[1].pci_devices.push(PciPassthroughConfig {
        bdf: "01:00.0".into(),
        vbdf: Some("00:02.0".into()),
        description: "p1-dup-phys".into(),
        iommu_stream_ids: vec![],
        irqs: vec![50],
    });
    let mut vm2 = cfg.vms[1].clone();
    vm2.name = "".into();
    vm2.id = cfg.vms[0].id;
    cfg.vms.push(vm2);

    // Pathological IVSHMEM naming collision trap + overflowing PA + duplicate/unknown peers
    cfg.ivshmem_channels = vec![
        IvshmemChannelConfig {
            name: "ivshmem-ch1".into(),
            phys_addr: u64::MAX - 100,
            size: u64::MAX - 10,
            peers: vec![
                IvshmemPeer {
                    vm_name: "vm-2-fixed".into(),
                    bdf: "00:02.0".into(),
                },
                IvshmemPeer {
                    vm_name: "vm-2-fixed".into(),
                    bdf: "00:02.0".into(),
                },
                IvshmemPeer {
                    vm_name: "no-such-vm".into(),
                    bdf: "invalid".into(),
                },
            ],
        },
        IvshmemChannelConfig {
            name: "".into(),
            phys_addr: 0x5000_0003,
            size: 0,
            peers: vec![],
        },
    ];

    // ACL with reg_addr = 2 (aligning down to 0 would trigger ACL_ZERO_REG_ADDR if unguarded)
    cfg.default_sys_reg_acl.push(SysRegAcl {
        name: "LOW_ADDR".into(),
        reg_addr: 2,
        write_mask: 0,
        set_only_mask: 0xFF,
        clear_only_mask: 0x0F,
        cache_value: 0,
    });

    let report = auto_fix_config(&mut cfg);
    assert!(report.fixed_count > 0);
    assert!(
        report.validation_after.is_valid(),
        "pathological config must validate cleanly after auto_fix_config, remaining: {:?}",
        report.validation_after.diagnostics
    );
    assert_eq!(report.validation_after.error_count(), 0);
}

#[test]
fn dts_exporter_handles_64bit_addresses_mpidrs_escaping_and_compiles_via_dtc() {
    let mut cfg = qemu_virt_preset();
    cfg.board_name = "test-\"board\"\\line1\nline2".into();
    cfg.platform.cpu_count = 12;
    cfg.platform.cpu_mpidrs = (0..12u64).map(|i| 0x1_0000_0000 + i).collect();
    cfg.platform.ram_regions = vec![MemoryRegion::ram("high-ram", 0x10_0000_0000, 0x8000_0000)];
    cfg.vms[0].name = "vm-\"quoted\"".into();
    cfg.vms[0].os_images.bootargs = "console=ttyAMA0 msg=\"hi\\there\"".into();
    cfg.vms[0].vcpu_count = 12;
    cfg.vms[0].vcpu_affinity.clear();
    cfg.vms[0].passthrough_devices.push(PassthroughDevice {
        name: "dev 1".into(),
        compatible: "vendor,\"dev\"".into(),
        mmio_regions: vec![MemoryRegion::mmio("m0", 0x12_0000_0000, 0x1000)],
        irqs: vec![40],
        sys_reg_acls: vec![],
    });
    cfg.vms[0].passthrough_devices.push(PassthroughDevice {
        name: "dev/1".into(),
        compatible: "vendor,dev2".into(),
        mmio_regions: vec![MemoryRegion::mmio("m1", 0x12_0001_0000, 0x1000)],
        irqs: vec![41],
        sys_reg_acls: vec![],
    });

    let sys_dts = export_system_dts(&cfg);
    assert!(sys_dts.contains("#address-cells = <2>;"));
    assert!(sys_dts.contains("cpu@10000000b {"));
    let sys_dtb = compile_dts_to_dtb(&sys_dts).expect("64-bit MPIDR system DTS must compile");
    assert_eq!(&sys_dtb[..4], &[0xd0, 0x0d, 0xfe, 0xed]);

    let vm_dts = export_vm_dts(&cfg, &cfg.vms[0].name).unwrap();
    assert!(vm_dts.contains("cpu@b {"));
    assert!(!vm_dts.contains("vcpu_affinity = <>;"));
    let vm_dtb = compile_dts_to_dtb(&vm_dts).expect("escaped VM DTS must compile");
    assert_eq!(&vm_dtb[..4], &[0xd0, 0x0d, 0xfe, 0xed]);
}

#[test]
fn qemu_exporter_prevents_shell_injection_and_handles_edge_cases() {
    let mut cfg = qemu_virt_preset();
    cfg.board_name = "evil\nrm -rf / #".into();
    cfg.platform.cpu_count = 0;
    cfg.platform.ram_regions = vec![
        MemoryRegion::ram("r0", 0x4000_0000, u64::MAX - 0x1000),
        MemoryRegion::ram("r1", 0x8000_0000, 0x1000_0000),
    ];
    cfg.vms[0].virtio_devices[0].backend_path = "disk,$(id),a'b; echo pwned.img".into();
    cfg.vms[0].virtio_devices[0].name = "blk0`whoami`".into();

    let opts = QemuLaunchOptions {
        qemu_bin: "/usr/bin/qemu $(touch /tmp/pwn)".into(),
        hypervisor_bin: "hyp's;rm -rf /".into(),
        config_blob_path: "cfg,file.h1cfg".into(),
        dtb_path: "sys dtb.dtb".into(),
        enable_kvm: true,
        gdb_port: Some(1234),
    };

    let script = export_qemu_script(&cfg, &opts);
    // Comment line must not contain injected newline command
    let comment_line = script
        .lines()
        .find(|l| l.starts_with("# Auto-generated"))
        .unwrap();
    assert!(!script.lines().any(|l| l.trim_start().starts_with("rm -rf")));
    assert!(comment_line.contains("evil rm -rf"));

    // Dynamic arguments must be safely POSIX single-quoted & commas doubled for QemuOpts
    assert!(script.contains("exec '/usr/bin/qemu $(touch /tmp/pwn)' \\"));
    assert!(script.contains("-enable-kvm"));
    assert!(script.contains("-cpu host"));
    assert!(script.contains("-smp 1"));
    assert!(script.contains("file=disk,,$(id),,a'\\''b; echo pwned.img"));
    assert!(script.contains("file=cfg,,file.h1cfg"));

    // Verify generated script is syntactically valid bash (`bash -n`)
    let mut child = std::process::Command::new("bash")
        .arg("-n")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn bash -n");
    use std::io::Write;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "bash -n rejected generated QEMU script: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn all_twenty_scenario_board_combinations_pass_full_export_and_codec_pipeline() {
    for sc in list_scenarios() {
        for b in list_board_presets() {
            let cfg = apply_scenario(sc.id, &b.id).unwrap();
            let rep = validate_config(&cfg);
            assert!(
                rep.is_valid(),
                "scenario '{}' on '{}' invalid: {:?}",
                sc.id,
                b.id,
                rep.diagnostics
            );

            // Compact binary .h1cfg roundtrip
            let blob = encode_h1cfg(&cfg).unwrap();
            let decoded = decode_h1cfg(&blob).unwrap();
            assert_eq!(decoded, cfg);

            // System & VM DTS live compilation via dtc
            let sys_dts = export_system_dts(&cfg);
            let sys_dtb = compile_dts_to_dtb(&sys_dts)
                .unwrap_or_else(|e| panic!("sys DTS ({}, {}) failed dtc: {e}", sc.id, b.id));
            assert_eq!(&sys_dtb[..4], &[0xd0, 0x0d, 0xfe, 0xed]);

            for vm in &cfg.vms {
                let vm_dts = export_vm_dts(&cfg, &vm.name).unwrap();
                let vm_dtb = compile_dts_to_dtb(&vm_dts).unwrap_or_else(|e| {
                    panic!("VM {} DTS ({}, {}) failed dtc: {e}", vm.name, sc.id, b.id)
                });
                assert_eq!(&vm_dtb[..4], &[0xd0, 0x0d, 0xfe, 0xed]);
            }

            // QEMU script export
            let script = export_qemu_script(&cfg, &QemuLaunchOptions::default());
            assert!(script.contains("#!/usr/bin/env bash"));
        }
    }
}
