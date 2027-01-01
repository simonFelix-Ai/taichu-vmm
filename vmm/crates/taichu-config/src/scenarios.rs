// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::format;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use crate::error::ConfigError;
use crate::presets::preset_by_id;
use crate::schema::{
    HyperSystemConfig, IvshmemChannelConfig, IvshmemPeer, MemAttr, MemoryRegion, PassthroughDevice,
    SchedPolicy, UartKind, VirtioDeviceConfig, VmConfig, VmOsImages, VmType, PAGE_SIZE_4K,
    STAGE2_ADDRESS_LIMIT,
};

/// Metadata describing a built-in Taichu commercial industry scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "std", derive(serde::Serialize))]
pub struct ScenarioInfo {
    pub id: &'static str,
    pub name: &'static str,
    pub name_zh: &'static str,
    pub summary: &'static str,
    pub summary_zh: &'static str,
    pub recommended_board: &'static str,
}

const SCENARIOS: [ScenarioInfo; 4] = [
    ScenarioInfo {
        id: "auto-cockpit-adas",
        name: "Automotive Cockpit + ADAS Domain Consolidation",
        name_zh: "智能汽车 · 舱驾一体域控",
        summary: "Linux smart cockpit Service VM + hard real-time RTOS vehicle control domain + high-speed 4 MiB IVSHMEM IPC",
        summary_zh: "Linux 智能座舱服务域 + 硬实时 RTOS 车控域 + 4 MiB 高速零拷贝 IVSHMEM 共享内存通道",
        recommended_board: "qemu-virt",
    },
    ScenarioInfo {
        id: "industrial-plc-vision",
        name: "Industrial PLC Motion Control + AI Vision",
        name_zh: "工业制造 · 精密运动控制 + AI 视觉",
        summary: "Hard real-time PLC domain with exclusive CPU cores + Linux AI vision inference domain with storage/network",
        summary_zh: "独占物理核的硬实时 PLC 运动控制域 + Linux AI 视觉推理域与外设直通隔离",
        recommended_board: "qemu-virt",
    },
    ScenarioInfo {
        id: "rail-energy-safety",
        name: "Rail & Energy Dual-Domain Safety Monitor",
        name_zh: "轨交能源 · 安全监控双域隔离",
        summary: "High-reliability real-time safety monitor domain + isolated operations & telemetry communication domain",
        summary_zh: "高可靠硬实时安全监控域 + 运维通信域 + 严格外设与中断硬件隔离",
        recommended_board: "qemu-virt",
    },
    ScenarioInfo {
        id: "edge-dual-linux",
        name: "Edge Computing Dual-Linux Security Isolation",
        name_zh: "边缘计算 · 双业务安全隔离",
        summary: "Two isolated Linux partitions (Control Plane + Data Plane) connected via zero-copy IVSHMEM IPC",
        summary_zh: "双独立 Linux 安全隔离域（控制面 + 业务面）+ 2 MiB 零拷贝 IVSHMEM 高速通道",
        recommended_board: "qemu-virt",
    },
];

struct VmBlueprint {
    name: &'static str,
    vm_type: VmType,
    real_time: bool,
    priority: u32,
    policy: SchedPolicy,
    pref_ram: u64,
    min_ram: u64,
    os_name: &'static str,
    bootargs_suffix: Option<&'static str>,
    fixed_bootargs: &'static str,
    gets_virtio: bool,
    swap_dev_half: bool,
}

struct ScenarioBlueprint {
    id: &'static str,
    vm0: VmBlueprint,
    vm1: VmBlueprint,
    ivshmem: Option<(&'static str, u64, &'static str)>,
}

const BLUEPRINTS: [ScenarioBlueprint; 4] = [
    ScenarioBlueprint {
        id: "auto-cockpit-adas",
        vm0: VmBlueprint {
            name: "cockpit-linux",
            vm_type: VmType::Service,
            real_time: false,
            priority: 100,
            policy: SchedPolicy::RoundRobin,
            pref_ram: 0x2000_0000,
            min_ram: 0x0800_0000,
            os_name: "Linux-Cockpit",
            bootargs_suffix: Some("root=/dev/vda rw"),
            fixed_bootargs: "",
            gets_virtio: true,
            swap_dev_half: false,
        },
        vm1: VmBlueprint {
            name: "vehicle-rtos",
            vm_type: VmType::User,
            real_time: true,
            priority: 20,
            policy: SchedPolicy::StaticPriority,
            pref_ram: 0x1000_0000,
            min_ram: 0x0400_0000,
            os_name: "Zephyr-RT",
            bootargs_suffix: None,
            fixed_bootargs: "rtos.mode=can-adas-ctrl",
            gets_virtio: false,
            swap_dev_half: false,
        },
        ivshmem: Some(("cockpit-adas-ipc", 0x0040_0000, "00:02.0")),
    },
    ScenarioBlueprint {
        id: "industrial-plc-vision",
        vm0: VmBlueprint {
            name: "plc-motion-rtos",
            vm_type: VmType::Kernel,
            real_time: true,
            priority: 10,
            policy: SchedPolicy::RateMonotonic,
            pref_ram: 0x1000_0000,
            min_ram: 0x0400_0000,
            os_name: "RTOS-PLC",
            bootargs_suffix: None,
            fixed_bootargs: "plc.cycle_us=250",
            gets_virtio: false,
            swap_dev_half: true,
        },
        vm1: VmBlueprint {
            name: "ai-vision-linux",
            vm_type: VmType::Service,
            real_time: false,
            priority: 110,
            policy: SchedPolicy::RoundRobin,
            pref_ram: 0x2000_0000,
            min_ram: 0x0800_0000,
            os_name: "Linux-Vision",
            bootargs_suffix: Some("root=/dev/vda rw"),
            fixed_bootargs: "",
            gets_virtio: true,
            swap_dev_half: true,
        },
        ivshmem: Some(("plc-vision-ring", 0x0020_0000, "00:03.0")),
    },
    ScenarioBlueprint {
        id: "rail-energy-safety",
        vm0: VmBlueprint {
            name: "safety-monitor-rtos",
            vm_type: VmType::Kernel,
            real_time: true,
            priority: 15,
            policy: SchedPolicy::StaticPriority,
            pref_ram: 0x1000_0000,
            min_ram: 0x0400_0000,
            os_name: "Safety-RTOS",
            bootargs_suffix: None,
            fixed_bootargs: "sil4.watchdog=enabled",
            gets_virtio: false,
            swap_dev_half: false,
        },
        vm1: VmBlueprint {
            name: "ops-gateway-linux",
            vm_type: VmType::User,
            real_time: false,
            priority: 120,
            policy: SchedPolicy::RoundRobin,
            pref_ram: 0x2000_0000,
            min_ram: 0x0800_0000,
            os_name: "Linux-Ops",
            bootargs_suffix: Some("root=/dev/vda ro"),
            fixed_bootargs: "",
            gets_virtio: true,
            swap_dev_half: false,
        },
        ivshmem: None,
    },
    ScenarioBlueprint {
        id: "edge-dual-linux",
        vm0: VmBlueprint {
            name: "edge-control-linux",
            vm_type: VmType::Service,
            real_time: false,
            priority: 90,
            policy: SchedPolicy::RoundRobin,
            pref_ram: 0x2000_0000,
            min_ram: 0x0800_0000,
            os_name: "Linux-Control",
            bootargs_suffix: Some("root=/dev/vda rw"),
            fixed_bootargs: "",
            gets_virtio: true,
            swap_dev_half: false,
        },
        vm1: VmBlueprint {
            name: "edge-workload-linux",
            vm_type: VmType::User,
            real_time: false,
            priority: 100,
            policy: SchedPolicy::RoundRobin,
            pref_ram: 0x2000_0000,
            min_ram: 0x0800_0000,
            os_name: "Linux-Workload",
            bootargs_suffix: Some("root=/dev/ram0 rw"),
            fixed_bootargs: "",
            gets_virtio: false,
            swap_dev_half: false,
        },
        ivshmem: Some(("edge-dataplane-shm", 0x0020_0000, "00:02.0")),
    },
];

/// Lists all 4 built-in commercial industry scenarios.
pub fn list_scenarios() -> &'static [ScenarioInfo] {
    &SCENARIOS
}

/// Applies an industry scenario template onto any built-in board preset, dynamically
/// computing non-overlapping PA/IPA, CPU core affinity, IRQ, and IVSHMEM allocations.
pub fn apply_scenario(scenario_id: &str, board_id: &str) -> Result<HyperSystemConfig, ConfigError> {
    let base =
        preset_by_id(board_id).ok_or_else(|| ConfigError::UnknownPreset(board_id.to_string()))?;

    let norm_id = scenario_id.trim().to_ascii_lowercase();
    let bp = BLUEPRINTS
        .iter()
        .find(|b| b.id == norm_id)
        .ok_or_else(|| ConfigError::UnknownScenario(scenario_id.to_string()))?;

    let mut board_devs = Vec::new();
    let mut board_virtio = Vec::new();
    for vm in &base.vms {
        board_devs.extend(vm.passthrough_devices.iter().cloned());
        board_virtio.extend(vm.virtio_devices.iter().cloned());
    }

    let mut cfg = base.clone();
    cfg.ivshmem_channels.clear();
    cfg.vms.clear();

    let mut free_ram =
        compute_free_ram_spans(&cfg.platform.ram_regions, &cfg.hypervisor_reserved_ram);
    let cpu_total = cfg.platform.cpu_count.max(1);
    let (vm0_cpus, vm1_cpus) = partition_cpus(cpu_total, bp.id);
    let exclusive_cpus = cpu_total > 1;
    let (even_devs, odd_devs) = split_devices(board_devs);
    let (vm0_devs, vm1_devs) = if bp.vm0.swap_dev_half {
        (odd_devs, even_devs)
    } else {
        (even_devs, odd_devs)
    };

    let uart_prefix = match cfg.platform.uart.kind {
        UartKind::Pl011 => format!(
            "console=ttyAMA0,{} earlycon=pl011",
            cfg.platform.uart.baud_rate
        ),
        UartKind::Dw8250 | UartKind::Ns16550 => {
            format!(
                "console=ttyS0,{} earlycon=uart8250",
                cfg.platform.uart.baud_rate
            )
        }
    };

    let ram0 = alloc_ram_chunk(&mut free_ram, bp.vm0.pref_ram, bp.vm0.min_ram)
        .ok_or_else(|| ConfigError::Serialization("insufficient RAM for VM0".into()))?;
    let ram1 = alloc_ram_chunk(&mut free_ram, bp.vm1.pref_ram, bp.vm1.min_ram)
        .ok_or_else(|| ConfigError::Serialization("insufficient RAM for VM1".into()))?;

    let mut virtio_pool = Some(board_virtio);
    let vm0_virtio = if bp.vm0.gets_virtio {
        virtio_pool.take().unwrap_or_default()
    } else {
        Vec::new()
    };
    let vm1_virtio = if bp.vm1.gets_virtio {
        virtio_pool.take().unwrap_or_default()
    } else {
        Vec::new()
    };

    cfg.vms.push(build_vm_from_bp(
        0,
        &bp.vm0,
        vm0_cpus,
        exclusive_cpus,
        ram0,
        vm0_devs,
        vm0_virtio,
        &uart_prefix,
    ));
    cfg.vms.push(build_vm_from_bp(
        1,
        &bp.vm1,
        vm1_cpus,
        exclusive_cpus,
        ram1,
        vm1_devs,
        vm1_virtio,
        &uart_prefix,
    ));

    if let Some((ch_name, size, bdf)) = bp.ivshmem {
        let mut channel = IvshmemChannelConfig {
            name: ch_name.to_string(),
            phys_addr: 0,
            size,
            peers: vec![
                IvshmemPeer {
                    vm_name: bp.vm0.name.to_string(),
                    bdf: bdf.to_string(),
                },
                IvshmemPeer {
                    vm_name: bp.vm1.name.to_string(),
                    bdf: bdf.to_string(),
                },
            ],
        };
        channel.phys_addr = find_aligned_span(&free_ram, size, channel.bar2_alignment())
            .ok_or_else(|| ConfigError::Serialization("insufficient RAM for IVSHMEM".into()))?;
        cfg.ivshmem_channels.push(channel);
    }

    Ok(cfg)
}

fn partition_cpus(cpu_total: u32, scenario_id: &str) -> (Vec<u32>, Vec<u32>) {
    if cpu_total == 1 {
        return (vec![0], vec![]);
    }
    let split = match scenario_id {
        "industrial-plc-vision" if cpu_total >= 4 => 1,
        _ => cpu_total / 2,
    };
    ((0..split).collect(), (split..cpu_total).collect())
}

fn split_devices(devs: Vec<PassthroughDevice>) -> (Vec<PassthroughDevice>, Vec<PassthroughDevice>) {
    let mut d0 = Vec::new();
    let mut d1 = Vec::new();
    for (idx, dev) in devs.into_iter().enumerate() {
        if idx % 2 == 0 {
            d0.push(dev);
        } else {
            d1.push(dev);
        }
    }
    (d0, d1)
}

#[allow(clippy::too_many_arguments)]
fn build_vm_from_bp(
    id: u16,
    bp: &VmBlueprint,
    vcpu_affinity: Vec<u32>,
    exclusive_cpus: bool,
    ram: (u64, u64),
    passthrough_devices: Vec<PassthroughDevice>,
    virtio_devices: Vec<VirtioDeviceConfig>,
    uart_prefix: &str,
) -> VmConfig {
    let (ram_pa, ram_size) = ram;
    let kernel_pa = ram_pa + 0x0008_0000;
    let dtb_pa = ram_pa + (ram_size / 2).min(0x0400_0000);
    let kernel_sz = (ram_size / 4).min(0x0200_0000);
    let affinity = if vcpu_affinity.is_empty() {
        vec![0]
    } else {
        vcpu_affinity
    };
    let vcpu_count = affinity.len() as u32;
    let bootargs = match bp.bootargs_suffix {
        Some(suf) => format!("{uart_prefix} {suf}"),
        None => bp.fixed_bootargs.to_string(),
    };

    VmConfig {
        id,
        name: bp.name.to_string(),
        vm_type: bp.vm_type,
        real_time: bp.real_time,
        one_to_one_map: true,
        priority: bp.priority,
        sched_policy: bp.policy,
        time_slice_us: 1000,
        vcpu_count,
        vcpu_affinity: affinity,
        exclusive_cpus,
        memory: vec![MemoryRegion::ram(
            format!("{}-ram", bp.name),
            ram_pa,
            ram_size,
        )],
        passthrough_devices,
        pci_devices: Vec::new(),
        virtio_devices,
        extra_irqs: Vec::new(),
        virtual_pl011: true,
        os_images: VmOsImages {
            os_name: bp.os_name.to_string(),
            bootargs,
            kernel_load_pa: kernel_pa,
            kernel_entry_ipa: kernel_pa,
            kernel_size: kernel_sz,
            dtb_load_pa: dtb_pa,
            dtb_entry_ipa: dtb_pa,
            dtb_size: 0x0010_0000,
            ramdisk_load_pa: 0,
            ramdisk_entry_ipa: 0,
            ramdisk_size: 0,
        },
    }
}

/// Choose a physical address for a new VM without moving existing allocations.
/// Prefer the requested PA, then a 2 MiB or page-aligned gap in a single bank.
pub fn find_free_vm_ram(cfg: &HyperSystemConfig, preferred: u64, size: u64) -> Option<u64> {
    if size == 0 || size % PAGE_SIZE_4K != 0 {
        return None;
    }
    let mut free = declared_ram_spans(&cfg.platform.ram_regions);
    for r in cfg
        .hypervisor_reserved_ram
        .iter()
        .chain(cfg.vms.iter().flat_map(|vm| {
            vm.memory.iter().chain(
                vm.passthrough_devices
                    .iter()
                    .flat_map(|dev| &dev.mmio_regions),
            )
        }))
    {
        subtract_span(&mut free, r.host_pa, r.host_end()?);
    }
    for ch in &cfg.ivshmem_channels {
        if ch.phys_addr != 0 {
            subtract_span(&mut free, ch.phys_addr, ch.phys_addr.checked_add(ch.size)?);
        }
    }
    // Some presets stage payloads outside their final guest RAM. This memory
    // is still live while the loader copies the kernel, DTB and ramdisk.
    for vm in &cfg.vms {
        let images = &vm.os_images;
        for (pa, len) in [
            (images.kernel_load_pa, images.kernel_size),
            (images.dtb_load_pa, images.dtb_size),
            (images.ramdisk_load_pa, images.ramdisk_size),
        ] {
            if len != 0 {
                subtract_span(&mut free, pa, pa.checked_add(len)?);
            }
        }
    }
    if preferred % PAGE_SIZE_4K == 0
        && preferred
            .checked_add(size)
            .is_some_and(|end| free.iter().any(|&(lo, hi)| lo <= preferred && end <= hi))
    {
        return Some(preferred);
    }
    find_aligned_span(&free, size, 0x0020_0000)
        .or_else(|| find_aligned_span(&free, size, PAGE_SIZE_4K))
}

// The validator requires each region to fit in a single bank. Never merge
// adjacent or overlapping banks. subtract_span cuts every affected span.
fn declared_ram_spans(banks: &[MemoryRegion]) -> Vec<(u64, u64)> {
    let mut spans: Vec<_> = banks
        .iter()
        .filter(|r| r.attr != MemAttr::Device && !r.read_only)
        .filter_map(|r| Some((r.host_pa, r.host_end()?.min(STAGE2_ADDRESS_LIMIT))))
        .filter(|(s, e)| e > s)
        .collect();
    // A board can describe a protected window inside a larger RAM bank.
    for r in banks
        .iter()
        .filter(|r| r.attr == MemAttr::Device || r.read_only)
    {
        subtract_span(&mut spans, r.host_pa, r.host_pa.saturating_add(r.size));
    }
    spans.sort_unstable();
    spans
}

/// Computes free RAM intervals `[start, end)` by subtracting `reserved` from each bank.
pub(crate) fn compute_free_ram_spans(
    platform_ram: &[MemoryRegion],
    reserved: &[MemoryRegion],
) -> Vec<(u64, u64)> {
    let mut free: Vec<(u64, u64)> = if platform_ram.is_empty() {
        vec![(0x4000_0000, 0x1_0000_0000)]
    } else {
        declared_ram_spans(platform_ram)
    };

    for res in reserved {
        if let Some(r_end) = res.host_end() {
            subtract_span(&mut free, res.host_pa, r_end);
        }
    }
    free
}

pub(crate) fn subtract_span(spans: &mut Vec<(u64, u64)>, cut_start: u64, cut_end: u64) {
    if cut_end <= cut_start {
        return;
    }
    let mut next = Vec::with_capacity(spans.len() + 1);
    for &(s, e) in spans.iter() {
        if cut_end <= s || cut_start >= e {
            next.push((s, e));
        } else {
            if s < cut_start {
                next.push((s, cut_start));
            }
            if cut_end < e {
                next.push((cut_end, e));
            }
        }
    }
    *spans = next;
}

/// Find a fitting span without relaxing the caller's alignment requirement.
pub(crate) fn find_aligned_span(free: &[(u64, u64)], size: u64, align: u64) -> Option<u64> {
    debug_assert!(align.is_power_of_two());
    free.iter().find_map(|&(start, end)| {
        let aligned = start.checked_add(align - 1)? & !(align - 1);
        (aligned.checked_add(size)? <= end).then_some(aligned)
    })
}

fn alloc_ram_chunk(
    free: &mut Vec<(u64, u64)>,
    preferred_size: u64,
    min_size: u64,
) -> Option<(u64, u64)> {
    const ALIGN_2M: u64 = 0x0020_0000;
    for (size, alignment) in [
        (preferred_size, ALIGN_2M),
        (min_size, ALIGN_2M),
        (min_size, PAGE_SIZE_4K),
    ] {
        if let Some(start) = find_aligned_span(free, size, alignment) {
            subtract_span(free, start, start + size);
            return Some((start, size));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_windows_exclude_new_ram_and_realigned_shared_memory() {
        let mut rom = MemoryRegion::ram("rom", 0x2000_0000, 0x0200_0000);
        rom.read_only = true;
        for mut window in [rom, MemoryRegion::mmio("io", 0x2000_0000, 0x0200_0000)] {
            let mut cfg = crate::qemu_virt_preset();
            cfg.platform.ram_regions.push(window.clone());
            cfg.ivshmem_channels[0].phys_addr = window.host_pa + PAGE_SIZE_4K;
            let report = crate::auto_fix_config(&mut cfg);
            assert!(report.validation_after.valid, "{report:?}");
            assert!(cfg.ivshmem_channels[0].phys_addr >= 0x4000_0000);
            assert_eq!(crate::auto_fix_config(&mut cfg).fixed_count, 0);

            // A broader writable bank must not hide a protected subrange.
            window.host_pa = 0x4c00_0000;
            cfg.platform.ram_regions[1] = window.clone();
            assert_eq!(
                find_free_vm_ram(&cfg, window.host_pa, window.size),
                Some(0x4e00_0000)
            );
        }
    }

    #[test]
    fn new_vm_requires_writable_ram_inside_the_stage2_output_range() {
        let mut cfg = crate::qemu_virt_preset();
        let limit = 1u64 << 48;
        let size = 0x0800_0000;
        let mut rom = MemoryRegion::ram("rom", 0x2000_0000, size);
        rom.read_only = true;
        cfg.platform.ram_regions = vec![
            MemoryRegion::ram("high", limit - size + PAGE_SIZE_4K, size),
            MemoryRegion::mmio("device", 0x1000_0000, size),
            rom,
        ];
        for hint in [limit, limit - size + PAGE_SIZE_4K, 0x1000_0000, 0x2000_0000] {
            assert_eq!(find_free_vm_ram(&cfg, hint, size), None);
        }
        cfg.platform.ram_regions[0].host_pa -= PAGE_SIZE_4K;
        assert_eq!(
            find_free_vm_ram(&cfg, 0x1000_0000, size),
            Some(limit - size)
        );
        cfg.platform.ram_regions[0].size += PAGE_SIZE_4K;
        assert_eq!(
            find_free_vm_ram(&cfg, limit - size + PAGE_SIZE_4K, size),
            Some(limit - size)
        );
    }

    #[test]
    fn new_vm_uses_physical_gaps_without_relocating_channels() {
        let mut cfg = crate::qemu_virt_preset();
        let preferred = cfg.ivshmem_channels[0].phys_addr;
        let size = 0x0200_0000;
        // Both kernels and DTBs are staged below 0x5000_0000.
        assert_eq!(find_free_vm_ram(&cfg, preferred, size), Some(0x4b20_0000));
        assert_eq!(
            find_free_vm_ram(&cfg, 0x4400_0000, 128 << 20),
            Some(0x9020_0000)
        );
        cfg.vms[1].os_images.ramdisk_load_pa = 0x4b20_0000;
        cfg.vms[1].os_images.ramdisk_size = 0x0008_0000;
        assert_eq!(find_free_vm_ram(&cfg, 0x4b20_0000, size), Some(0x4b40_0000));
        cfg.vms[1].os_images.ramdisk_load_pa = u64::MAX - 1;
        assert_eq!(find_free_vm_ram(&cfg, preferred, size), None);
        cfg.vms[1].os_images.ramdisk_size = 0;
        cfg.ivshmem_channels[0].phys_addr = 0;
        assert_eq!(find_free_vm_ram(&cfg, preferred, size), Some(preferred));
        cfg.vms[0].memory[0].guest_ipa = preferred;
        assert_eq!(find_free_vm_ram(&cfg, preferred, size), Some(preferred));

        cfg.platform.ram_regions = vec![
            MemoryRegion::ram("first", 0, PAGE_SIZE_4K),
            MemoryRegion::ram("second", PAGE_SIZE_4K, PAGE_SIZE_4K),
        ];
        assert_eq!(find_free_vm_ram(&cfg, preferred, PAGE_SIZE_4K), Some(0));
        assert_eq!(find_free_vm_ram(&cfg, 0, 2 * PAGE_SIZE_4K), None);
        assert_eq!(find_free_vm_ram(&cfg, 0, 0), None);
        assert_eq!(find_free_vm_ram(&cfg, 0, 1), None);
    }
}
