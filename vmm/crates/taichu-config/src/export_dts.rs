// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::fmt::Write;

use crate::error::ConfigError;
use crate::schema::{
    parse_bdf, GicVersion, HyperSystemConfig, MemoryRegion, UartKind, VirtioDeviceKind, VmConfig,
    GIC_SPI_BASE,
};

fn fmt_u64_cells(val: u64) -> String {
    let hi = (val >> 32) as u32;
    let lo = (val & 0xffff_ffff) as u32;
    format!("0x{hi:08x} 0x{lo:08x}")
}

fn fmt_reg_pairs(regions: &[MemoryRegion], use_guest_ipa: bool) -> String {
    let mut parts = Vec::with_capacity(regions.len());
    for r in regions {
        let addr = if use_guest_ipa {
            r.guest_ipa
        } else {
            r.host_pa
        };
        parts.push(format!("{} {}", fmt_u64_cells(addr), fmt_u64_cells(r.size)));
    }
    parts.join(" ")
}

/// Escapes a string literal for safe embedding inside DTS double quotes (`"..."`).
fn escape_dts_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                // Each dtc escape represents one byte, even for C1 controls.
                for byte in c.encode_utf8(&mut [0; 4]).as_bytes() {
                    let _ = write!(out, "\\x{byte:02x}");
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn sanitize_node_name(name: &str, fallback_prefix: &str, idx: usize) -> String {
    let (raw_base, raw_unit) = match name.split_once('@') {
        Some((b, u)) => (b, Some(u)),
        None => (name, None),
    };

    let mut base: String = raw_base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ',' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    if base.is_empty()
        || !base
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
    {
        if base.is_empty() {
            base = format!("{fallback_prefix}-{idx}");
        } else {
            base = format!("{fallback_prefix}-{base}");
        }
    }

    if let Some(unit) = raw_unit {
        let trimmed = unit
            .strip_prefix("0x")
            .or_else(|| unit.strip_prefix("0X"))
            .unwrap_or(unit);
        if !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_hexdigit() || b == b',') {
            return format!("{base}@{}", trimmed.to_ascii_lowercase());
        }
    }
    base
}

/// Exports a complete Taichu system Device Tree Source (`.dts`) matching the node
/// layout parsed by `vmk_config.c` (`/cpus`, `/memory`, `/hypervisor`, `/hyper`, `/ivshmem`).
pub fn export_system_dts(cfg: &HyperSystemConfig) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/dts-v1/;\n");
    let _ = writeln!(out, "/ {{");
    let _ = writeln!(
        out,
        "\tcompatible = \"{}\";",
        escape_dts_str(&cfg.platform.compatible)
    );
    let _ = writeln!(
        out,
        "\tmodel = \"Taichu ({})\";",
        escape_dts_str(&cfg.board_name)
    );
    let _ = writeln!(out, "\t#address-cells = <2>;");
    let _ = writeln!(out, "\t#size-cells = <2>;");
    let _ = writeln!(out, "\tinterrupt-parent = <&gic>;\n");

    // /cpus
    let mut mpidrs = Vec::with_capacity(cfg.platform.cpu_count as usize);
    let mut wide_mpidr = false;
    let mut seen_mpidrs = BTreeSet::new();
    let mut unique_mpidrs = true;
    for i in 0..cfg.platform.cpu_count {
        let mpidr = cfg
            .platform
            .cpu_mpidrs
            .get(i as usize)
            .copied()
            .unwrap_or(i as u64);
        if mpidr > u32::MAX as u64 {
            wide_mpidr = true;
        }
        if !seen_mpidrs.insert(mpidr) {
            unique_mpidrs = false;
        }
        mpidrs.push(mpidr);
    }

    let _ = writeln!(out, "\tcpus {{");
    if wide_mpidr {
        let _ = writeln!(out, "\t\t#address-cells = <2>;");
    } else {
        let _ = writeln!(out, "\t\t#address-cells = <1>;");
    }
    let _ = writeln!(out, "\t\t#size-cells = <0>;");
    let cpu_compat = escape_dts_str(&cfg.platform.cpu_compatible);
    for (i, &mpidr) in mpidrs.iter().enumerate() {
        let unit = if unique_mpidrs { mpidr } else { i as u64 };
        let _ = writeln!(out, "\t\tcpu@{unit:x} {{");
        let _ = writeln!(out, "\t\t\tdevice_type = \"cpu\";");
        let _ = writeln!(out, "\t\t\tcompatible = \"{cpu_compat}\";");
        let _ = writeln!(out, "\t\t\tenable-method = \"psci\";");
        if wide_mpidr {
            let _ = writeln!(out, "\t\t\treg = <{}>;", fmt_u64_cells(mpidr));
        } else {
            let _ = writeln!(out, "\t\t\treg = <0x{mpidr:x}>;");
        }
        let _ = writeln!(out, "\t\t}};");
    }
    let _ = writeln!(out, "\t}};\n");

    // /memory
    if !cfg.platform.ram_regions.is_empty() {
        let _ = writeln!(out, "\tmemory {{");
        let _ = writeln!(out, "\t\tdevice_type = \"memory\";");
        let _ = writeln!(
            out,
            "\t\treg = <{}>;",
            fmt_reg_pairs(&cfg.platform.ram_regions, false)
        );
        let _ = writeln!(out, "\t}};\n");
    }

    // /intc (GIC)
    let gic = &cfg.platform.gic;
    let _ = writeln!(out, "\tgic: interrupt-controller@{:x} {{", gic.gicd_base);
    let _ = writeln!(out, "\t\tinterrupt-controller;");
    let _ = writeln!(out, "\t\t#interrupt-cells = <3>;");
    let _ = writeln!(out, "\t\t#address-cells = <2>;");
    let _ = writeln!(out, "\t\t#size-cells = <2>;");
    match gic.version {
        GicVersion::V2 => {
            let _ = writeln!(out, "\t\tcompatible = \"arm,gic-400\";");
            let _ = writeln!(
                out,
                "\t\treg = <{} {} {} {} {} {} {} {}>;",
                fmt_u64_cells(gic.gicd_base),
                fmt_u64_cells(gic.gicd_size),
                fmt_u64_cells(gic.gicc_base),
                fmt_u64_cells(gic.gicc_size),
                fmt_u64_cells(gic.gich_base),
                fmt_u64_cells(gic.gich_size),
                fmt_u64_cells(gic.gicv_base),
                fmt_u64_cells(gic.gicv_size)
            );
        }
        GicVersion::V3 | GicVersion::V4 => {
            let _ = writeln!(out, "\t\tcompatible = \"arm,gic-v3\";");
            let _ = writeln!(out, "\t\t#redistributor-regions = <1>;");
            let _ = writeln!(out, "\t\tranges;");
            let _ = writeln!(
                out,
                "\t\treg = <{} {} {} {}>;",
                fmt_u64_cells(gic.gicd_base),
                fmt_u64_cells(gic.gicd_size),
                fmt_u64_cells(gic.gicr_base),
                fmt_u64_cells(gic.gicr_size)
            );
            if gic.gits_size > 0 {
                let _ = writeln!(out, "\t\tits@{:x} {{", gic.gits_base);
                let _ = writeln!(out, "\t\t\tcompatible = \"arm,gic-v3-its\";");
                let _ = writeln!(out, "\t\t\tmsi-controller;");
                let _ = writeln!(
                    out,
                    "\t\t\treg = <{} {}>;",
                    fmt_u64_cells(gic.gits_base),
                    fmt_u64_cells(gic.gits_size)
                );
                let _ = writeln!(out, "\t\t}};");
            }
        }
    }
    let _ = writeln!(out, "\t}};\n");

    // /timer
    let t = &cfg.platform.timer;
    let _ = writeln!(out, "\ttimer {{");
    let _ = writeln!(out, "\t\tcompatible = \"arm,armv8-timer\";");
    let _ = writeln!(
        out,
        "\t\tinterrupts = <1 0x{:x} 0xf08 1 0x{:x} 0xf08 1 0x{:x} 0xf08 1 0x{:x} 0xf08>;",
        t.phys_secure.saturating_sub(16),
        t.phys_nonsecure.saturating_sub(16),
        t.virt.saturating_sub(16),
        t.hyp.saturating_sub(16)
    );
    let _ = writeln!(out, "\t\talways-on;");
    let _ = writeln!(out, "\t}};\n");

    // /hyper-console
    let uart = &cfg.platform.uart;
    let uart_compat = match uart.kind {
        UartKind::Pl011 => "\"hyper-console\", \"arm,pl011\", \"arm,primecell\"",
        UartKind::Dw8250 => "\"hyper-console\", \"snps,dw-apb-uart\"",
        UartKind::Ns16550 => "\"hyper-console\", \"ns16550a\"",
    };
    let _ = writeln!(out, "\thyper-console@{:x} {{", uart.base_addr);
    let _ = writeln!(out, "\t\tcompatible = {uart_compat};");
    let _ = writeln!(
        out,
        "\t\treg = <{} {}>;",
        fmt_u64_cells(uart.base_addr),
        fmt_u64_cells(uart.size)
    );
    // IRQ 0 selects polling. SPI index 0 is a real interrupt (INTID 32).
    if let Some(uart_spi) = uart.irq.checked_sub(GIC_SPI_BASE) {
        let _ = writeln!(out, "\t\tinterrupts = <0 0x{uart_spi:x} 4>;");
    }
    let _ = writeln!(out, "\t\tclock-frequency = <{}>;", uart.clock_hz);
    let _ = writeln!(out, "\t\treg-shift = <{}>;", uart.reg_shift);
    let _ = writeln!(out, "\t}};\n");

    // /hypervisor (Taichu Rust control plane node) & /hyper (legacy vmk_config.c path)
    for node_name in ["hypervisor", "hyper"] {
        let _ = writeln!(out, "\t{node_name} {{");
        let _ = writeln!(out, "\t\tcompatible = \"hyper1,config\";");
        let _ = writeln!(out, "\t\tdebug_level = <{}>;", cfg.debug_level);
        let _ = writeln!(out, "\t\ttick_rate = <{}>;", cfg.tick_rate_hz);
        if !cfg.vms.is_empty() {
            let vm_dtbs: Vec<String> = cfg
                .vms
                .iter()
                .map(|vm| {
                    format!(
                        "{} {}",
                        fmt_u64_cells(vm.os_images.dtb_load_pa),
                        fmt_u64_cells(vm.os_images.dtb_size)
                    )
                })
                .collect();
            let _ = writeln!(out, "\t\tvm_dtb = <{}>;", vm_dtbs.join(" "));
        }
        if !cfg.ivshmem_channels.is_empty() {
            write_ivshmem_node(&mut out, cfg, "\t\t");
        }
        let _ = writeln!(out, "\t}};\n");
    }

    // Top-level /ivshmem node for direct FDT lookup
    if !cfg.ivshmem_channels.is_empty() {
        write_ivshmem_node(&mut out, cfg, "\t");
    }

    let _ = writeln!(out, "}};");
    out
}

fn write_ivshmem_node(out: &mut String, cfg: &HyperSystemConfig, indent: &str) {
    let _ = writeln!(out, "{indent}ivshmem {{");
    let _ = writeln!(out, "{indent}\t#address-cells = <2>;");
    let _ = writeln!(out, "{indent}\t#size-cells = <2>;");
    for (idx, ch) in cfg.ivshmem_channels.iter().enumerate() {
        let sub = format!("{indent}\t");
        let _ = writeln!(out, "{sub}channel@{idx:x} {{");
        let _ = writeln!(
            out,
            "{sub}\tivshmem_name = \"{}\";",
            escape_dts_str(&ch.name)
        );
        let _ = writeln!(
            out,
            "{sub}\treg = <{} {}>;",
            fmt_u64_cells(ch.phys_addr),
            fmt_u64_cells(ch.size)
        );
        if !ch.peers.is_empty() {
            let vm_list: Vec<String> = ch
                .peers
                .iter()
                .map(|p| format!("\"{}\"", escape_dts_str(&p.vm_name)))
                .collect();
            let bdfs: Vec<String> = ch
                .peers
                .iter()
                .map(|p| format!("0x{:04x}", parse_bdf(&p.bdf).unwrap_or(0)))
                .collect();
            let _ = writeln!(out, "{sub}\tvm = {};", vm_list.join(", "));
            let _ = writeln!(out, "{sub}\tbdf = <{}>;", bdfs.join(" "));
        }
        let _ = writeln!(out, "{sub}}};");
    }
    let _ = writeln!(out, "{indent}}};");
}

/// Exports a per-VM Device Tree Source (`.dts`) matching `vmk_config.c` paths
/// (`/cpus`, `/memory`, `/vm`, `/vm/pass_through`, `/vm/virtio`).
pub fn export_vm_dts(cfg: &HyperSystemConfig, vm_name: &str) -> Result<String, ConfigError> {
    let vm = cfg
        .vms
        .iter()
        .find(|v| v.name == vm_name)
        .ok_or_else(|| ConfigError::VmNotFound(vm_name.to_string()))?;
    Ok(render_vm_dts(cfg, vm))
}

/// Renders a VM's Device Tree Source directly from a [`VmConfig`].
pub fn render_vm_dts(cfg: &HyperSystemConfig, vm: &VmConfig) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "/dts-v1/;\n");
    let _ = writeln!(out, "/ {{");
    let _ = writeln!(
        out,
        "\tcompatible = \"{}\";",
        escape_dts_str(&cfg.platform.compatible)
    );
    let _ = writeln!(out, "\t#address-cells = <2>;");
    let _ = writeln!(out, "\t#size-cells = <2>;");
    let _ = writeln!(out, "\tinterrupt-parent = <&vgic>;\n");

    let _ = writeln!(out, "\tchosen {{");
    let _ = writeln!(
        out,
        "\t\tbootargs = \"{}\";",
        escape_dts_str(&vm.os_images.bootargs)
    );
    let _ = writeln!(out, "\t}};\n");

    // /cpus
    let _ = writeln!(out, "\tcpus {{");
    let _ = writeln!(out, "\t\t#address-cells = <1>;");
    let _ = writeln!(out, "\t\t#size-cells = <0>;");
    let cpu_compat = escape_dts_str(&cfg.platform.cpu_compatible);
    for i in 0..vm.vcpu_count {
        let _ = writeln!(out, "\t\tcpu@{i:x} {{");
        let _ = writeln!(out, "\t\t\tdevice_type = \"cpu\";");
        let _ = writeln!(out, "\t\t\tcompatible = \"{cpu_compat}\";");
        let _ = writeln!(out, "\t\t\tenable-method = \"psci\";");
        let _ = writeln!(out, "\t\t\treg = <0x{i:x}>;");
        let _ = writeln!(out, "\t\t}};");
    }
    let _ = writeln!(out, "\t}};\n");

    // /memory describes the guest's address space, including remapped RAM.
    if !vm.memory.is_empty() {
        let _ = writeln!(out, "\tmemory {{");
        let _ = writeln!(out, "\t\tdevice_type = \"memory\";");
        let _ = writeln!(out, "\t\treg = <{}>;", fmt_reg_pairs(&vm.memory, true));
        let _ = writeln!(out, "\t}};\n");
    }

    // Virtual GIC node
    let gic = &cfg.platform.gic;
    let _ = writeln!(out, "\tvgic: interrupt-controller@{:x} {{", gic.gicd_base);
    let _ = writeln!(out, "\t\tinterrupt-controller;");
    let _ = writeln!(out, "\t\t#interrupt-cells = <3>;");
    if matches!(gic.version, GicVersion::V2) {
        let _ = writeln!(out, "\t\tcompatible = \"arm,gic-400\";");
        let _ = writeln!(
            out,
            "\t\treg = <{} {} {} {}>;",
            fmt_u64_cells(gic.gicd_base),
            fmt_u64_cells(gic.gicd_size),
            fmt_u64_cells(gic.gicc_base),
            fmt_u64_cells(gic.gicc_size)
        );
    } else {
        let _ = writeln!(out, "\t\tcompatible = \"arm,gic-v3\";");
        let _ = writeln!(
            out,
            "\t\treg = <{} {} {} {}>;",
            fmt_u64_cells(gic.gicd_base),
            fmt_u64_cells(gic.gicd_size),
            fmt_u64_cells(gic.gicr_base),
            fmt_u64_cells(gic.gicr_size)
        );
    }
    let _ = writeln!(out, "\t}};\n");

    // /vm node matching vmk_config.c
    let _ = writeln!(out, "\tvm {{");
    let _ = writeln!(out, "\t\tvm_name = \"{}\";", escape_dts_str(&vm.name));
    let _ = writeln!(out, "\t\ttype = <{}>;", vm.vm_type as u32);
    let _ = writeln!(out, "\t\tvm_feature = <{}>;", u32::from(!vm.real_time));
    let _ = writeln!(out, "\t\tsched_type = <{}>;", vm.sched_policy as u32);
    let _ = writeln!(out, "\t\tpriority = <{}>;", vm.priority.min(254));
    let _ = writeln!(out, "\t\tvcpu_count = <{}>;", vm.vcpu_count);
    if !vm.vcpu_affinity.is_empty() {
        let aff_cells: Vec<String> = vm
            .vcpu_affinity
            .iter()
            .map(|&c| fmt_u64_cells(c as u64))
            .collect();
        let _ = writeln!(out, "\t\tvcpu_affinity = <{}>;", aff_cells.join(" "));
    }
    let _ = writeln!(
        out,
        "\t\timage_info = <{} {}>;",
        fmt_u64_cells(vm.os_images.kernel_load_pa),
        fmt_u64_cells(vm.os_images.kernel_size)
    );
    let _ = writeln!(
        out,
        "\t\tramdisk_info = <{} {}>;",
        fmt_u64_cells(vm.os_images.ramdisk_load_pa),
        fmt_u64_cells(vm.os_images.ramdisk_size)
    );
    if vm.virtual_pl011 {
        let _ = writeln!(out, "\t\tvpl011;");
    }

    // /vm/pass_through
    if !vm.passthrough_devices.is_empty() || !vm.pci_devices.is_empty() {
        let _ = writeln!(out, "\t\tpass_through {{");
        let _ = writeln!(out, "\t\t\t#address-cells = <2>;");
        let _ = writeln!(out, "\t\t\t#size-cells = <2>;");
        let mut used_nodes = BTreeSet::<String>::new();
        if !vm.pci_devices.is_empty() {
            // The legacy PCI endpoint list below requires this exact node name.
            used_nodes.insert("pcie".into());
        }
        for (dev_idx, dev) in vm.passthrough_devices.iter().enumerate() {
            let mut node = sanitize_node_name(&dev.name, "dev", dev_idx);
            if !used_nodes.insert(node.clone()) {
                let mut suffix = 1usize;
                loop {
                    let cand = match node.split_once('@') {
                        Some((b, u)) => format!("{b}-{suffix}@{u}"),
                        None => format!("{node}-{suffix}"),
                    };
                    if used_nodes.insert(cand.clone()) {
                        node = cand;
                        break;
                    }
                    suffix += 1;
                }
            }
            let _ = writeln!(out, "\t\t\t{node} {{");
            if !dev.compatible.is_empty() {
                let _ = writeln!(
                    out,
                    "\t\t\t\tcompatible = \"{}\";",
                    escape_dts_str(&dev.compatible)
                );
            }
            if !dev.mmio_regions.is_empty() {
                // vmk_config.c consumes the host resources in reg. For remapped
                // devices, give the guest addresses in the same region order.
                let _ = writeln!(
                    out,
                    "\t\t\t\treg = <{}>;",
                    fmt_reg_pairs(&dev.mmio_regions, false)
                );
                if dev.mmio_regions.iter().any(|r| r.guest_ipa != r.host_pa) {
                    let _ = writeln!(
                        out,
                        "\t\t\t\ttaichu,guest-reg = <{}>;",
                        fmt_reg_pairs(&dev.mmio_regions, true)
                    );
                }
            }
            if !dev.irqs.is_empty() {
                let irq_cells: Vec<String> = dev
                    .irqs
                    .iter()
                    .map(|&irq| format!("0 0x{:x} 4", irq.saturating_sub(GIC_SPI_BASE)))
                    .collect();
                let _ = writeln!(out, "\t\t\t\tinterrupts = <{}>;", irq_cells.join(" "));
            }
            let _ = writeln!(out, "\t\t\t}};");
        }
        if !vm.pci_devices.is_empty() {
            let bdfs: Vec<String> = vm
                .pci_devices
                .iter()
                .map(|p| format!("0x{:04x}", parse_bdf(&p.bdf).unwrap_or(0)))
                .collect();
            let _ = writeln!(out, "\t\t\tpcie {{");
            let _ = writeln!(out, "\t\t\t\tbdf = <{}>;", bdfs.join(" "));
            let _ = writeln!(out, "\t\t\t}};");
        }
        let _ = writeln!(out, "\t\t}};");
    }

    // /vm/virtio
    if !vm.virtio_devices.is_empty() {
        let _ = writeln!(out, "\t\tvirtio {{");
        for (idx, vdev) in vm.virtio_devices.iter().enumerate() {
            let node = match vdev.kind {
                VirtioDeviceKind::Blk => format!("virtio-blk@{idx:x}"),
                VirtioDeviceKind::Net => format!("virtio-net@{idx:x}"),
                VirtioDeviceKind::Console => format!("virtio-console@{idx:x}"),
                VirtioDeviceKind::Rng => format!("virtio-rng@{idx:x}"),
                VirtioDeviceKind::Gpu => format!("virtio-gpu@{idx:x}"),
            };
            let _ = writeln!(out, "\t\t\t{node} {{");
            let _ = writeln!(
                out,
                "\t\t\t\tdev_name = \"{}\";",
                escape_dts_str(&vdev.name)
            );
            if matches!(vdev.kind, VirtioDeviceKind::Blk) {
                let _ = writeln!(
                    out,
                    "\t\t\t\tblkfile = \"{}\";",
                    escape_dts_str(&vdev.backend_path)
                );
            }
            if let Some(mac) = &vdev.mac_addr {
                let _ = writeln!(out, "\t\t\t\tmac = \"{}\";", escape_dts_str(mac));
            }
            let _ = writeln!(out, "\t\t\t}};");
        }
        let _ = writeln!(out, "\t\t}};");
    }

    let _ = writeln!(out, "\t}};");
    let _ = writeln!(out, "}};");
    out
}

/// Compiles a DTS string into a Flattened Device Tree (`.dtb`) binary using `dtc`.
#[cfg(feature = "std")]
pub fn compile_dts_to_dtb(dts: &str) -> Result<Vec<u8>, ConfigError> {
    use std::io::Write as IoWrite;
    use std::process::{Command, Stdio};

    let mut child = Command::new("dtc")
        .args(["-I", "dts", "-O", "dtb", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| ConfigError::DtcFailed(format!("failed to spawn dtc: {e}")))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(dts.as_bytes()).map_err(|e| {
            ConfigError::DtcFailed(format!("failed to write DTS to dtc stdin: {e}"))
        })?;
    }

    let output = child
        .wait_with_output()
        .map_err(|e| ConfigError::DtcFailed(format!("failed waiting on dtc: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ConfigError::DtcFailed(format!(
            "dtc exited with {}: {}",
            output.status,
            stderr.trim()
        )));
    }

    Ok(output.stdout)
}
