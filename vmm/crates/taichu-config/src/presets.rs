// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use crate::boot::{self, KernelProfile};
use crate::schema::{
    BoardPresetInfo, BootMetadata, GicConfig, GicVersion, HardwarePlatform, HyperSystemConfig,
    IvshmemChannelConfig, IvshmemPeer, MemoryRegion, PassthroughDevice, SchedPolicy, SmmuConfig,
    SysRegAcl, TimerIrqs, UartConfig, UartKind, VirtioDeviceConfig, VirtioDeviceKind, VmConfig,
    VmOsImages, VmType, PAGE_SIZE_4K,
};

fn gic_v3(gicd: (u64, u64), gicr: (u64, u64), gits: (u64, u64), max_spi_irq: u32) -> GicConfig {
    GicConfig {
        version: GicVersion::V3,
        gicd_base: gicd.0,
        gicd_size: gicd.1,
        gicr_base: gicr.0,
        gicr_size: gicr.1,
        gits_base: gits.0,
        gits_size: gits.1,
        gicc_base: 0,
        gicc_size: 0,
        gich_base: 0,
        gich_size: 0,
        gicv_base: 0,
        gicv_size: 0,
        maintenance_irq: 25,
        max_spi_irq,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_vm(
    id: u16,
    name: &str,
    vm_type: VmType,
    real_time: bool,
    one_to_one_map: bool,
    priority: u32,
    vcpu_affinity: Vec<u32>,
    memory: Vec<MemoryRegion>,
    passthrough_devices: Vec<PassthroughDevice>,
    virtio_devices: Vec<VirtioDeviceConfig>,
    os_images: VmOsImages,
) -> VmConfig {
    VmConfig {
        id,
        name: name.to_string(),
        vm_type,
        real_time,
        one_to_one_map,
        priority,
        sched_policy: SchedPolicy::StaticPriority,
        time_slice_us: 1000,
        vcpu_count: vcpu_affinity.len() as u32,
        vcpu_affinity,
        exclusive_cpus: true,
        memory,
        passthrough_devices,
        pci_devices: Vec::new(),
        virtio_devices,
        extra_irqs: Vec::new(),
        virtual_pl011: true,
        os_images,
    }
}

fn os_imgs(
    os_name: &str,
    bootargs: &str,
    kernel: (u64, u64, u64),
    dtb: (u64, u64, u64),
) -> VmOsImages {
    VmOsImages {
        os_name: os_name.to_string(),
        bootargs: bootargs.to_string(),
        kernel_load_pa: kernel.0,
        kernel_entry_ipa: kernel.1,
        kernel_size: kernel.2,
        dtb_load_pa: dtb.0,
        dtb_entry_ipa: dtb.1,
        dtb_size: dtb.2,
        ramdisk_load_pa: 0,
        ramdisk_entry_ipa: 0,
        ramdisk_size: 0,
    }
}

fn make_system(
    board_name: &str,
    platform: HardwarePlatform,
    reserved_ram: (&str, u64, u64),
    vms: Vec<VmConfig>,
    ivshmem_channels: Vec<IvshmemChannelConfig>,
    default_sys_reg_acl: Vec<SysRegAcl>,
    boot_metadata: BootMetadata,
) -> HyperSystemConfig {
    HyperSystemConfig {
        signature: "hyper1_system_config".to_string(),
        revision: 1,
        board_name: board_name.to_string(),
        tick_rate_hz: 1000,
        debug_level: 3,
        platform,
        hypervisor_reserved_ram: vec![MemoryRegion::ram(
            reserved_ram.0,
            reserved_ram.1,
            reserved_ram.2,
        )],
        vms,
        ivshmem_channels,
        default_sys_reg_acl,
        boot_metadata,
    }
}

/// Returns metadata for the tested Taichu board presets.
pub fn list_board_presets() -> Vec<BoardPresetInfo> {
    vec![
        BoardPresetInfo {
            id: "qemu-virt".into(),
            name: "QEMU ARM64 virt".into(),
            soc: "linux,dummy-virt".into(),
            cpu_arch: "4x Cortex-A53".into(),
            cpu_count: 4,
            ram_mib: 4096,
            gic_version: GicVersion::V3,
            description: "QEMU aarch64 virt machine with GICv3, PL011 @ 0x09000000, SMMUv3, 2 VMs, and IVSHMEM IPC".into(),
        },
        BoardPresetInfo {
            id: "atk-dlrk3588".into(),
            name: "ALIENTEK ATK-DLRK3588".into(),
            soc: "rockchip,rk3588".into(),
            cpu_arch: "4x Cortex-A55 + 4x Cortex-A76".into(),
            cpu_count: 8,
            ram_mib: 1024,
            gic_version: GicVersion::V3,
            description: "ATK-DLRK3588 RAM boot with Linux and FreeRTOS; the preset covers the 1 GiB Taichu partitioning window".into(),
        },
    ]
}

/// Instantiates a built-in [`HyperSystemConfig`] preset by identifier.
pub fn preset_by_id(id: &str) -> Option<HyperSystemConfig> {
    match id.trim().to_ascii_lowercase().as_str() {
        "qemu-virt" | "qemu" => Some(qemu_virt_preset()),
        // Boot profiles share the same board ID and match the corresponding
        // kernel's embedded configuration, including its virtual register ACL.
        "qemu-smoke" => Some(qemu_smoke_preset()),
        "qemu-dual" => Some(qemu_dual_os_preset()),
        "rk3588-dual" => Some(rk3588_dual_os_preset()),
        "atk-dlrk3588" | "rk3588" | "dlrk3588" => Some(atk_dlrk3588_preset()),
        _ => None,
    }
}

/// 1. QEMU ARM64 `virt` preset.
pub fn qemu_virt_preset() -> HyperSystemConfig {
    let platform = HardwarePlatform {
        compatible: "linux,dummy-virt".into(),
        cpu_compatible: "arm,cortex-a53".into(),
        cpu_count: 4,
        cpu_mpidrs: vec![0, 1, 2, 3],
        ram_regions: vec![MemoryRegion::ram("system-ram", 0x4000_0000, 0x1_0000_0000)],
        uart: UartConfig {
            kind: UartKind::Pl011,
            base_addr: 0x0900_0000,
            size: PAGE_SIZE_4K,
            irq: 33,
            clock_hz: 24_000_000,
            baud_rate: 115_200,
            reg_shift: 0,
            reg_io_width: 4,
        },
        gic: gic_v3(
            (0x0800_0000, 0x1_0000),
            (0x080a_0000, 0xf6_0000),
            (0x0808_0000, 0x2_0000),
            255,
        ),
        timer: TimerIrqs::default(),
        smmu: Some(SmmuConfig {
            compatible: "arm,smmu-v3".into(),
            base_addr: 0x0905_0000,
            size: 0x2_0000,
            irqs: vec![106, 107, 108, 109],
        }),
        pci_ranges: Vec::new(),
        vdev_bus_base: 0x50_0000_0000,
        vdev_bus_size: 0x1_0000_0000,
    };

    let vms = vec![
        make_vm(
            0,
            "dom0-linux",
            VmType::Service,
            false,
            true,
            100,
            vec![0, 1],
            vec![MemoryRegion::ram("dom0-ram", 0x5000_0000, 0x4000_0000)],
            Vec::new(),
            vec![
                VirtioDeviceConfig {
                    name: "virtio-blk0".into(),
                    kind: VirtioDeviceKind::Blk,
                    backend_path: "nand_flash.img".into(),
                    mmio_base: Some(0x0a00_3e00),
                    irq: Some(79),
                    mac_addr: None,
                },
                VirtioDeviceConfig {
                    name: "virtio-net0".into(),
                    kind: VirtioDeviceKind::Net,
                    backend_path: "tap0".into(),
                    mmio_base: Some(0x0a00_3c00),
                    irq: Some(78),
                    mac_addr: Some("52:54:aa:bb:cc:dd".into()),
                },
            ],
            os_imgs(
                "Linux",
                "console=ttyAMA0,115200 earlycon=pl011,0x09000000 root=/dev/vda rw",
                (0x4400_0000, 0x5008_0000, 0x0200_0000),
                (0x4a00_0000, 0x5400_0000, 0x0010_0000),
            ),
        ),
        make_vm(
            1,
            "rtos-vm1",
            VmType::User,
            true,
            true,
            50,
            vec![2, 3],
            vec![MemoryRegion::ram("vm1-ram", 0xc000_0000, 0x4000_0000)],
            Vec::new(),
            Vec::new(),
            os_imgs(
                "Zephyr-RT",
                "console=ttyAMA0,115200 earlycon=pl011,0x09000000",
                (0x4700_0000, 0xc008_0000, 0x0200_0000),
                (0x4b00_0000, 0xc400_0000, 0x0010_0000),
            ),
        ),
    ];

    let ivshmem = vec![IvshmemChannelConfig {
        name: "ivshmem-ipc0".into(),
        phys_addr: 0x9000_0000,
        size: 0x0020_0000,
        peers: vec![
            IvshmemPeer {
                vm_name: "dom0-linux".into(),
                bdf: "00:02.0".into(),
            },
            IvshmemPeer {
                vm_name: "rtos-vm1".into(),
                bdf: "00:02.0".into(),
            },
        ],
    }];

    make_system(
        "qemu-virt",
        platform,
        ("taichu-el2", boot::EL2_IMAGE_BASE, 0x03e0_0000),
        vms,
        ivshmem,
        Vec::new(),
        BootMetadata {
            load_addr: boot::EL2_IMAGE_BASE,
            load_path: "qemu-loader".into(),
            bootarg_node: "chosen".into(),
        },
    )
}

fn virtual_syscfg_acl() -> SysRegAcl {
    SysRegAcl {
        name: "VIRT_SYSCFG_CTL".into(),
        reg_addr: 0x0906_0000,
        write_mask: 0x0000_FFFF,
        set_only_mask: 0,
        clear_only_mask: 0,
        cache_value: 0,
    }
}

/// The embedded EL1 smoke test uses a 512 MiB QEMU machine. Its two partitions
/// and the IVSHMEM backing must fit even though only the first vCPU is started.
pub fn qemu_smoke_preset() -> HyperSystemConfig {
    let layout = KernelProfile::QemuSmoke;
    let mut cfg = qemu_virt_preset();
    cfg.platform.ram_regions[0].size = layout.el2_ram_end() - boot::EL2_RAM_START;
    let (linux, linux_size) = layout.private_bank(0);
    let (rtos, rtos_size) = layout.private_bank(1);
    cfg.vms[0].memory[0] = MemoryRegion::ram("dom0-ram", linux, linux_size);
    cfg.vms[1].memory[0] = MemoryRegion::ram("vm1-ram", rtos, rtos_size);
    cfg.vms[1].os_images.kernel_entry_ipa = rtos + 0x0008_0000;
    cfg.vms[1].os_images.dtb_entry_ipa = rtos + 0x0400_0000;
    for vm in &mut cfg.vms {
        vm.os_images.kernel_load_pa = vm.os_images.kernel_entry_ipa;
        vm.os_images.dtb_load_pa = vm.os_images.dtb_entry_ipa;
    }
    cfg.ivshmem_channels[0].phys_addr = layout.shared_base();
    cfg.ivshmem_channels[0].size = boot::SHARED_SIZE;
    cfg.default_sys_reg_acl.push(virtual_syscfg_acl());
    cfg
}

/// QEMU dual-guest RAM boot configuration.
pub fn qemu_dual_os_preset() -> HyperSystemConfig {
    let mut cfg = dual_os_layout();
    cfg.default_sys_reg_acl.push(virtual_syscfg_acl());
    cfg
}

fn dual_os_layout() -> HyperSystemConfig {
    let layout = KernelProfile::DualOs;
    let (linux, linux_size) = layout.private_bank(0);
    let (rtos, rtos_size) = layout.private_bank(1);
    let mut cfg = qemu_virt_preset();
    cfg.platform.ram_regions = vec![MemoryRegion::ram(
        "system-ram",
        boot::EL2_RAM_START,
        layout.el2_ram_end() - boot::EL2_RAM_START,
    )];
    cfg.hypervisor_reserved_ram = vec![MemoryRegion::ram(
        "taichu-el2",
        boot::EL2_IMAGE_BASE,
        0x03e0_0000,
    )];
    cfg.vms = vec![
        VmConfig {
            id: 0,
            name: "dom0-linux".into(),
            vm_type: VmType::Service,
            real_time: false,
            one_to_one_map: true,
            priority: 100,
            sched_policy: SchedPolicy::StaticPriority,
            time_slice_us: 1000,
            vcpu_count: 2,
            vcpu_affinity: vec![0, 1],
            exclusive_cpus: true,
            memory: vec![MemoryRegion::ram("dom0-ram", linux, linux_size)],
            passthrough_devices: Vec::new(),
            pci_devices: Vec::new(),
            virtio_devices: Vec::new(),
            extra_irqs: Vec::new(),
            virtual_pl011: true,
            os_images: VmOsImages {
                os_name: "Linux".into(),
                bootargs: "console=ttyAMA0,115200 earlycon=pl011,0x09000000 rdinit=/init".into(),
                kernel_load_pa: boot::LINUX_IMAGE_BASE,
                kernel_entry_ipa: boot::LINUX_IMAGE_BASE,
                kernel_size: 0x0300_0000,
                dtb_load_pa: 0x5400_0000,
                dtb_entry_ipa: 0x5400_0000,
                dtb_size: 0x0010_0000,
                ramdisk_load_pa: 0x5500_0000,
                ramdisk_entry_ipa: 0x5500_0000,
                ramdisk_size: 0x0100_0000,
            },
        },
        VmConfig {
            id: 1,
            name: "freertos-vm1".into(),
            vm_type: VmType::User,
            real_time: true,
            one_to_one_map: true,
            priority: 50,
            sched_policy: SchedPolicy::StaticPriority,
            time_slice_us: 1000,
            vcpu_count: 1,
            vcpu_affinity: vec![2],
            exclusive_cpus: true,
            memory: vec![MemoryRegion::ram("freertos-ram", rtos, rtos_size)],
            passthrough_devices: Vec::new(),
            pci_devices: Vec::new(),
            virtio_devices: Vec::new(),
            extra_irqs: Vec::new(),
            virtual_pl011: true,
            os_images: VmOsImages {
                os_name: "FreeRTOS".into(),
                bootargs: "".into(),
                kernel_load_pa: rtos,
                kernel_entry_ipa: rtos,
                kernel_size: 0x0040_0000,
                dtb_load_pa: 0,
                dtb_entry_ipa: 0,
                dtb_size: 0,
                ramdisk_load_pa: 0,
                ramdisk_entry_ipa: 0,
                ramdisk_size: 0,
            },
        },
    ];
    cfg.ivshmem_channels = vec![IvshmemChannelConfig {
        name: "ivshmem-ipc0".into(),
        phys_addr: layout.shared_base(),
        size: boot::SHARED_SIZE,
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
    }];
    cfg
}

/// ATK-DLRK3588 Linux + FreeRTOS RAM boot configuration.
pub fn atk_dlrk3588_preset() -> HyperSystemConfig {
    // The host GIC and UART are initialized in the RK3588 BSP. Keep the
    // tested virtual device addresses for both guests.
    let mut cfg = dual_os_layout();
    cfg.board_name = "atk-dlrk3588".into();
    cfg.platform.compatible = "rockchip,rk3588".into();
    cfg.platform.cpu_compatible = "arm,cortex-a55".into();
    cfg.platform.cpu_count = 8;
    cfg.platform.cpu_mpidrs = (0..8).map(|cpu| cpu << 8).collect();
    cfg.platform.smmu = None;
    cfg.hypervisor_reserved_ram.push(MemoryRegion::ram(
        "linux-boot-snapshot",
        boot::SNAPSHOT_BASE,
        boot::SNAPSHOT_SIZE,
    ));
    cfg.boot_metadata.load_addr = boot::EL2_IMAGE_BASE;
    cfg.boot_metadata.load_path = "taichu-rk3588-dual.img".into();
    cfg
}

/// Exact boot configuration for the RK3588 dual-OS kernel. The general board
/// preset leaves the ACL empty so callers can specify their own Vsyscfg window.
pub fn rk3588_dual_os_preset() -> HyperSystemConfig {
    let mut cfg = atk_dlrk3588_preset();
    cfg.default_sys_reg_acl.push(virtual_syscfg_acl());
    cfg
}
