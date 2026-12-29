# Taichu Commercial Type-1 Hypervisor: Product & System Architecture

**Document Status:** Commercial Product Architecture Specification<br>
**Target Architecture:** ARMv8-A EL2 (`aarch64-unknown-none-softfloat`) + Host Tooling (`x86_64` / `aarch64`)<br>
**Workspace Root:** Repository root ([Cargo.toml](../Cargo.toml))<br>
**Related Docs:** [README](../README.md) · [English README](../README_EN.md) · [User Guide](USER_GUIDE.md) · [Measurement Guide](RK3588_MEASUREMENT.md)

---

## 1. System Overview & Architectural Principles

**Taichu** is a commercial bare-metal (Type-1) ARMv8-A hypervisor running at **EL2** (Non-secure Hypervisor mode) designed for mixed-criticality embedded workloads—co-hosting safety/real-time partitions (RTOS, bare-metal control loops) alongside general-purpose rich OS partitions (Linux Dom0 / DomU) on industrial, automotive, and edge SoCs.

Taichu's commercial `#![no_std]` Rust architecture is built around five core engineering principles:

1. **Minimal Auditable Trusted Computing Base (TCB):** `#![no_std]` Rust isolates `unsafe` hardware access (EL2 boot assembly, exception vectors, system registers, raw page-table/MMIO volatile writes) behind `#![deny(unsafe_op_in_unsafe_fn)]` and explicit `// SAFETY:` contracts.
2. **Type-Safe Address & Resource Isolation:** `PhysAddr`, `VirtAddr`, `GuestPhysAddr`, `VmId`, `VcpuId`, and `IrqId` are distinct zero-cost Rust newtypes ([taichu-arch/src/lib.rs](../vmm/crates/taichu-arch/src/lib.rs)), eliminating PA/IPA/VA aliasing errors at compile time.
3. **Zero-Drift Single Source of Truth (`taichu-config`):** Hardware platform topology, memory partitions, vCPU pinning, passthrough devices, register ACLs, VirtIO devices, and IVSHMEM channels are defined once, statically validated before deployment, and compiled into CRC32-verified `.h1cfg` binary blobs and DTB artifacts.
4. **Hardware assignment policy**. The shipping kernels check physical RAM windows, shared memory, devices and IRQs against a trusted build profile. They do not configure an IOMMU or control DMA from other bus masters.
5. **Host-First Verification:** Architecture state machines (4KB page-table mapper, vGICv3 state machine, vPSCI handler, `taichu-config` conflict validator) compile and run deterministically under `cargo test` on `x86_64` hosts via `#[cfg(target_arch = "aarch64")]` gating on hardware intrinsics.

---

## 2. Multi-Crate Workspace & TCB Boundary

### 2.1 Workspace Crates

The public [workspace](../Cargo.toml) contains reusable libraries and benchmarks. The bare-metal kernel builds separately. Studio is an optional proprietary host application.

```text
+-----------------------------------------------------------------------------+
|                         HOST / USER-SPACE TOOLING                           |
|                                                                             |
|  +-----------------------+     REST API / MCP / CLI     +----------------+  |
|  |  Taichu Studio UI    | <--------------------------> | taichu-studio  |  |
|  |  (embedded UI)             |                              | (HTTP + CLI +  |  |
|  +-----------------------+                              |  MCP Server)   |  |
|                                                         +-------+--------+  |
|                                                                 |           |
|  +-----------------------+                                      v           |
|  |  taichu-dm            | <---- .h1cfg / virtqueue ----> +----------------+ |
|  |  (Dom0 Device Model:  |       ring validation         | taichu-config  | |
|  |   VirtIO blk/net/     |                               | (#![no_std] +  | |
|  |   IVSHMEM backend)    |                               |  alloc / std)  | |
|  +-----------------------+                               +-------+--------+ |
+------------------------------------------------------------------|----------+
                                                                   | .h1cfg
                                                                   v (CRC32)
+-----------------------------------------------------------------------------+
|                        BARE-METAL EL2 HYPERVISOR TCB                        |
|                                                                             |
|  +-----------------------------------------------------------------------+  |
|  | taichu-kernel (aarch64-unknown-none-softfloat, excluded from host)    |  |
|  |   aarch64-qemu.ld (4KiB sections) -> entry -> .h1cfg -> VM bringup   |  |
|  +----------------------------------+------------------------------------+  |
|                                     |                                       |
|           +-------------------------+-------------------------+             |
|           v                                                   v             |
|  +------------------------+                         +--------------------+  |
|  | taichu-core (#![no_std])|                         | taichu-config      |  |
|  |  - VM / vCPU lifecycle |                         | (no_std decode)    |  |
|  |  - RT priority sched   |                         +--------------------+  |
|  |  - Vdev MMIO bus & ACL |                                                 |
|  |  - Hypercall ABI       |                                                 |
|  |  - IVSHMEM / vPCI      |                                                 |
|  +------------+-----------+                                                 |
|               |                                                             |
|               v                                                             |
|  +-----------------------------------------------------------------------+  |
|  | taichu-arch (#![no_std] + minimal auditable ARM64 ASM)                |  |
|  |  - Types (PhysAddr, VirtAddr, GuestPhysAddr, VmId, VcpuId, IrqId)     |  |
|  |  - Boot & VBAR_EL2 vector table (16 entries, 2048B aligned)           |  |
|  |  - Stage-1 & Stage-2 4KB MMU walker + TLBI                            |  |
|  |  - GICv3 & VirtualGicV3 state machine + List Registers                |  |
|  |  - SMMUv3 register, stream table and command helpers                  |  |
|  |  - Generic Timer, PL011/8250 UART (`SerialConsole`), vPSCI 1.0/1.1    |  |
|  +-----------------------------------------------------------------------+  |
+-----------------------------------------------------------------------------+
```

### 2.2 Crate Responsibilities

| Crate | Target / `no_std` | Core Responsibilities |
| --- | --- | --- |
| **`taichu-config`** | `#![no_std]` + `alloc` (zero `serde`; `std` enables presets/scenarios/autofix/exporters) | Canonical config schema ([schema.rs](../vmm/crates/taichu-config/src/schema.rs)), static safety/conflict validator, and compact binary `.h1cfg` codec (`H1CFG_FLAG_COMPACT_BIN = 0x0002`, `crc32fast` only in `no_std`); `std` provides two tested board presets, 4 industry scenarios, 1-click conflict auto-fixer, and DTS/DTB/QEMU exporters. |
| **`taichu-arch`** | `#![no_std]` + `alloc` (`std` feature for host tests) | ARMv8-A EL2 primitives ([lib.rs](../vmm/crates/taichu-arch/src/lib.rs)): typed addresses/IDs, EL2 boot & `VBAR_EL2` vectors, batched Stage-1/Stage-2 4KB MMU, GICv3/vGICv3, SMMUv3 helpers, timer, UARTs, vPSCI. |
| **`taichu-core`** | `#![no_std]` + `alloc` (`std` feature for host tests) | VM/vCPU control blocks, lazy-zero `PhysFrameAllocator`, O(1) static pinning & 256-level RT priority scheduler, `Vdev` MMIO dispatch bus, CRU/PMUCRU bitmask ACL enforcement, vPCI ECAM & IVSHMEM mediation, SMCCC Hypercall ABI. |
| **`taichu-dm`** | `std` (host-testable Dom0 device model) | Memory-safe VirtIO split-virtqueue descriptor validator ([virtqueue.rs](../vmm/crates/taichu-dm/src/virtqueue.rs)) and backends for `VirtioBlkDevice` (`vblk.rs`), `VirtioNetDevice` (`vnet.rs`), and `VirtioConsoleDevice` (`vconsole.rs`). |
| **`taichu-kernel`** | `#![no_std]` (`aarch64-unknown-none-softfloat`, workspace `exclude`) | Zero-`serde` bare-metal ELF/BIN image: ARM64 boot header, [aarch64-qemu.ld](../vmm/crates/taichu-kernel/aarch64-qemu.ld) 4 KiB-aligned section layout, compile-time `$OUT_DIR/boot.h1cfg` embedding via `build.rs`, O(1) segregated freelist heap, `taichu-core` + `taichu-arch` wiring, IRQ/sync trap dispatch. |
| **`taichu-bench`** | `std` (host microbenchmark suite) | Release microbenchmark suite ([main.rs](../vmm/crates/taichu-bench/src/main.rs)) covering frame allocation, Stage-2 MMU, vGICv3, scheduler, `VdevBus`, VirtIO Blk/Net, `.h1cfg` codec/validation. |

### 2.3 Safe Rust vs. `unsafe` / Assembly TCB Boundary

| Layer | Language / Mode | Permitted `unsafe` Operations | Audit Invariant |
| --- | --- | --- | --- |
| **Assembly (`boot`, `vector`, `context`)** | AArch64 `global_asm!` (`#[cfg(target_arch = "aarch64")]`) | EL2 startup (`_start`), cache/MMU reset, BSS clear, stack setup, 2048B-aligned `VBAR_EL2` save/restore (`TrapFrame`), `eret`. | Must never share `hyper_sync_handler` with `guest_sync_handler`; EL2 faults route to dedicated panic dump. |
| **System Registers & Barriers (`sysreg`, `timer`)** | `unsafe` inline `asm!` wrapped in safe typed methods | `mrs`/`msr` on `HCR_EL2`, `VTTBR_EL2`, `VTCR_EL2`, `SCTLR_EL2`, `MAIR_EL2`, `TCR_EL2`, `TTBR0_EL2`, `CNTVOFF_EL2`, `ICC_*`/`ICH_*`, `tlbi`, `dsb`, `isb`. | Register field mutations go through bitfield constructors; raw register access never exposed outside `taichu-arch`. |
| **MMIO & Page Tables (`mmu`, `gicv3`, `smmuv3`, `uart`)** | Safe state machines + thin volatile `unsafe` leaf accessors | `read_volatile` / `write_volatile` on hardware-owned MMIO pages or Stage-1/2 descriptor tables allocated from `FrameAllocator`. | All bounds, alignment (`PAGE_SIZE_4K`), and ACL checks execute in **safe Rust** before touching raw pointers. |
| **Policy, Scheduling, Config, Vdev (`taichu-core`, `taichu-config`, `taichu-studio`)** | **100% Safe Rust** (`#![forbid(unsafe_code)]` target) | None. | Zero raw pointers, zero `strcpy`/`strncpy`, zero unchecked array indexing. |

---

## 3. Core Virtualization & Hardware Subsystems

### 3.1 EL2 Stage-1 & Stage-2 Memory Isolation

#### EL2 Stage-1 permissions

The primary builds one identity map in a reserved BSS pool before taking the first console or heap lock. Secondary CPUs use the same root. [The linker script](../vmm/crates/taichu-kernel/aarch64-qemu.ld) aligns permission changes to 4 KiB and checks that the image ends before the guest table pool at `0x42000000`. [The bootstrap code](../vmm/crates/taichu-kernel/src/stage1.rs) checks both ends of each mapping and reads back the root and `SCTLR_EL2.M/WXN` on each CPU.

| EL2 addresses | Attributes |
| --- | --- |
| Image header, entry code, vectors and the rest of `.text` | Normal, read-only, executable |
| `.rodata`, including the separately exported `.taichu_boot_config` range up to `.data` | Normal, read-only, XN |
| Other mapped RAM, including stacks, heap, tables and guest payload storage | Normal, read-write, XN |
| Platform MMIO window and the qualification CRU page | Device-nGnRnE, read-write, XN |

The EL2 RAM map starts at `0x40000000` and covers 512 MiB for QEMU smoke or 1 GiB for dual OS and RK3588. EL2 can write a guest image through a non-executable mapping. Guest execution uses a separate Stage-2 permission.

#### Guest Stage-2 geometry

[VM construction](../vmm/crates/taichu-core/src/vm.rs) takes the largest **exclusive** IPA end across the VM's RAM, device windows and IVSHMEM channels in which it participates. The resulting table owns its root and supplies both the walk geometry and VMID at first boot, CPU_ON, slot replacement and warm restart.

| Highest mapped IPA | Root for 4 KiB pages | VTCR_EL2.T0SZ | VTCR_EL2.SL0 |
| --- | --- | --- | --- |
| Below `2^39` | L1, three levels | 25 | 1 |
| From `2^39` to `2^48 - 1` | L0, four levels | 16 | 2 |

The kernel checks the selected walk against the CPU's [physical address range](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/LearnTheArchitecture-MemoryManagement-101811_0100_00_en.pdf#page=15). It also checks root, child-table and output physical addresses, caps the format at 48 bits and rejects VMIDs too wide for the CPU. A CPU with a 40-bit PARange cannot run this implementation's 48-bit walk. Each CPU verifies the programmed VTCR fields and VTTBR before entering the guest.

#### Table lifetime and TLB maintenance

[The mapper](../vmm/crates/taichu-arch/src/mmu.rs) prepares a block split before breaking the old mapping. It completes a synchronous invalidation before publishing the replacement. A split failure leaves that block intact. An unmap can still return an error after removing a prefix, for example when the next page is absent. All edits are synchronized before return.

Detached tables wait in a fixed-size batch. A full EL2 or guest invalidation completes before the allocator receives the frames, including during failed-map rollback. Leaf-only changes can use a targeted invalidation for up to 16 pages. Live callers must serialize updates and supply a synchronous invalidator covering all CPU walkers. See Arm's [TLB maintenance guidance](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/LearnTheArchitecture-MemoryManagement-101811_0100_00_en.pdf#page=21).

Whole-tree release requires a stronger condition. The kernel prevents re-entry, quiesces any assigned peripheral, retires the local interrupt state, disables Stage-2 and invalidates the old VMID before clearing VTTBR. A two-CPU Linux restart waits for the secondary's parking acknowledgement. A timeout leaves the old tables allocated. Any future DMA client sharing the tables will also need to stop device walks and invalidate device translation caches before release.

### 3.2 Interrupt Virtualization (`GICv3` & `vGICv3`)

- **Physical GICv3 Driver (`gicv3.rs`):** Initializes `GICD` (Distributor) and per-core `GICR` (Redistributor), enables system register interface (`ICC_SRE_EL2.SRE = 1`, `SRE_EL1` trapping control), and configures `ICH_HCR_EL2` / `ICH_VMCR_EL2` for EL1 virtual interrupt injection.
- **Virtual GICv3 State Machine (`vgicv3.rs`):**
  - Per-VM virtual Distributor (`vGICD`) and per-vCPU virtual Redistributor (`vGICR`) backed by Rust bitmaps for `pending`, `active`, `enabled`, `group`, priority, and affinity routing (`IROUTER`).
  - **SGI/PPI/SPI Routing:**
    - `ICC_SGI1R_EL1` / `ICC_ASGI1R_EL1` / `ICC_SGI0R_EL1` sysreg traps decode target affinity lists and inject virtual SGIs into peer vCPUs of the same VM.
    - Virtual PPIs (e.g., virtual timer INTID `27`) and virtual/passthrough SPIs (`32..=1019`) are injected via `VirtualGicV3::inject_irq`.
  - **List Register (`ICH_LR<n>_EL2`) Allocation & Maintenance IRQ:**
    - On vCPU resume (`vcpu_enter`), pending virtual interrupts are programmed into free hardware List Registers (`HW=1` for passthrough hardware SPIs with physical INTID linkage for automatic EOI deactivation; `HW=0` for emulated devices).
    - Overflow beyond hardware LR count sets `ICH_HCR_EL2.NPIE` / `UIE`, triggering a GICv3 maintenance interrupt to refill LRs deterministically as guests EOI active IRQs.

### 3.3 DMA and device assignment

CPU Stage-2 controls accesses issued by the guest CPUs. A device issuing DMA requires its own isolation mechanism. See [Arm's virtualization overview](https://developer.arm.com/-/media/Arm%20Developer%20Community/PDF/Learn%20the%20Architecture/Armv8-A%20virtualization.pdf#page=15). The [SMMUv3 module](../vmm/crates/taichu-arch/src/smmuv3.rs) supplies register and descriptor helpers. The kernel does not install device domains, disable global bypass or drain SMMU fault queues. Firmware and unassigned bus masters remain outside this protection.

[KernelProfile](../vmm/crates/taichu-config/src/boot.rs) checks the embedded configuration at build and boot, after general validation. The profile is selected by build features. Declaring an SMMU or a stream ID cannot authorize a physical device. Physical PCI assignments, extra physical IRQs and unlisted MMIO are rejected. The RK3588 qualification and workload profiles allow only the CAN1 PIO page at `0xfea60000` and INTID 374 for the RTOS on CPU 2. Dynamic replacement guests receive private RAM and emulated devices.

Enabling DMA passthrough on a new board requires verified requester-to-stream wiring, protected domains and bypass control, device reset, fault handling, synchronized invalidation and board tests for out-of-domain requests and teardown.

### 3.4 Static vCPU Pinning & Deterministic RT Priority Scheduling

- **Static Core Pinning:** Every `VcpuConfig` binds a `VcpuId` to an explicit physical CPU affinity mask (`cpu_affinity`) validated by `taichu-config`. Real-time VMs (`real_time = true` / `SchedPolicy::StaticPriority` or `SchedPolicy::RateMonotonic`) disallow shared core contention when dedicated pinning (`exclusive_cpus = true`) is requested.
- **Per-CPU 256-Level Priority Scheduler:**
  - Each physical CPU maintains an independent runqueue with a `[u64; 4]` (256-bit) ready bitmap and O(1) highest-priority selection (`trailing_zeros` / `clz` equivalent).
  - Priority `255` is reserved strictly for the per-CPU `IDLE` vCPU (`wfi` low-power loop); guest VMs occupy `0..=254` (enforced by `taichu-config` and clamped safely at runtime).
  - Preemption triggers deterministically via EL2 physical timer (`CNTHP_CTL_EL2` / `CNTHP_CVAL_EL2`), while guest virtual time uses `CNTVOFF_EL2` + trapped/virtualized `CNTV_*` (`CNTHCTL_EL2`).

### 3.5 `Vdev` MMIO Bus & CRU/PMUCRU Register Bitmask ACL

To enforce strict hardware and MMIO isolation:

1. **Strict `Vdev` MMIO Registry:** Each VM owns a sorted, non-overlapping table of `MmioRegion { base: GuestPhysAddr, size: u64, device: Box<dyn VdevHandler> }` (`vGICD`, `vGICR`, `vPL011`, `vPCI ECAM`, `IVSHMEM BAR0`, `SysRegAclDevice`).
2. **Deny-by-Default Unmapped Trap Handling:** If a Stage-2 Data Abort IPA does not match a registered `Vdev` handler or an explicit `SysRegAcl` entry, EL2 **injects a synchronous External/Data Abort into the guest** (or halts a misbehaving partition per fault policy) and logs the fault—**never** mapping arbitrary physical addresses on behalf of the guest.
3. **CRU/PMUCRU Bitmask ACL Engine (`SysRegAcl`):**
   - Enforces per-VM register bitmask policies at EL2 without runtime page-table churn.
   - Each SoC clock/reset/PMU register (`reg_addr` PA) in a VM's ACL specifies `{ reg_addr, mask, h_mask, l_mask, cache_value }` (supporting Rockchip's upper-16-bit write-enable protocol):
     - **Reads:** Return hardware register masked/ORed with `( !cache_value_union & pmu_pwr_dwn_st_bit )` only for registers explicitly listed in that VM's ACL.
     - **Writes:** Verify `(val & mask) & 0xFFFF_0000 != 0`; compute `effective = (val | ((val >> 16) & h_mask)) & !((val >> 16) & l_mask)`; reject unauthorized bits without modifying hardware.
   - Allowed CRU/PMUCRU physical pages are mapped **once at EL2 boot** as `Device-nGnRnE` (eliminating per-trap page-table churn).

### 3.6 VirtIO & IVSHMEM Device Model (`taichu-dm` & `taichu-core`)

- **Shared-Memory IVSHMEM (`IvshmemDevice` in `vdev.rs`):**
  - `taichu-config` validates non-overlapping backing regions and assigns unique `(vm_name, vBDF)` endpoints.
  - `BAR0` MMIO (`0x100` bytes) exposes `IVSHMEM_REG_ID` (`peer_id`), `IVSHMEM_REG_MAX_PEERS`, and `IVSHMEM_REG_DOORBELL` (`(target_peer << 16) | vector`).
  - Lookups use safe Rust slice/collection matching on `VmId` and `VdevBus` base addresses (avoiding unchecked index arithmetic), delivering doorbell events cleanly.
- **VirtIO Device Model (`taichu-dm` & `VirtioMmioTrap`):**
  - `taichu-core` traps guest VirtIO MMIO v2 register accesses via `VirtioMmioTrap`, while `taichu-dm` implements safe split-virtqueue descriptor chain processing (`SplitVirtqueue` in [virtqueue.rs](../vmm/crates/taichu-dm/src/virtqueue.rs)) and device backends (`VirtioBlkDevice`, `VirtioNetDevice`, `VirtioConsoleDevice`).
  - **Mandatory Bounds Hygiene:** `taichu-dm` unconditionally validates `desc_idx < queue_num`, enforces loop-bounded descriptor chains, checks guest GPA ranges against `GuestMemoryMap`, and safely reads/writes `avail`/`used` rings in all build profiles.

### 3.7 Capability-Checked Hypercall ABI (SMCCC `0x8600_0000..=0x8600_0005`)

Taichu implements an SMCCC Vendor-Specific Hypervisor Service Call ABI via `HVC #0` ([hypercall.rs](../vmm/crates/taichu-core/src/hypercall.rs)), occupying `0x8600_0000..=0x8600_0005` in `x0` so hypercalls never collide with standard ARM PSCI (`0x8400_xxxx` / `0xC400_xxxx`):

| Hypercall ID (`x0`) | Name | Arguments (`x1..x3`) | Behavior & Isolation Enforcement |
| --- | --- | --- | --- |
| `0x8600_0000` | `GET_VERSION` | None | Returns `TAICHU_ABI_VERSION` (`0x0001_0000`, v1.0) in `x0`. |
| `0x8600_0001` | `CONSOLE_PUTCHAR` | `x1`: byte (`x1 & 0xFF`) | Writes a character through the calling VM's virtual `Vpl011` device (`VdevBus`); returns `NotSupported` (`-1`) if no `Vpl011` is attached. |
| `0x8600_0002` | `IVSHMEM_NOTIFY` | `x1`: `channel_idx`, `x2`: `target_peer`, `x3`: `vector_id` | Bounds-checks `channel_idx` against the calling VM's own `IvshmemDevice` list before ringing the doorbell and logging an audit event. |
| `0x8600_0003` | `VM_YIELD` | None | Voluntarily yields the calling vCPU's remaining scheduler time slice (`HypercallOutcome::Yield`). |
| `0x8600_0004` | `VM_SHUTDOWN` | None | Transitions the calling VM partition to shutdown (`HypercallOutcome::ShutdownVm`) and records a `VmShutdown` telemetry event. |
| `0x8600_0005` | `GET_TELEMETRY` | `x1`: `query_index` | Reads bounded entries from the lock-free `TelemetryRing`; returns `(total << 32) | buffered` in `x1`, packed `(seq, kind, level, vm_id)` in `x2`, and `addr` in `x3`. |

Unknown SMCCC function IDs return `HypercallStatus::NotSupported` (`-1`) in `x0` without side effects. Future Dom0 cross-VM memory grant hypercalls (`MAP_GUEST_MEM`/`UNMAP_GUEST_MEM`) will likewise enforce caller `VmType::Service` privilege and Stage-2 ownership verification against the target VM's RAM regions.

---

## 4. Single-Source-of-Truth Configuration Pipeline

Taichu provides a unified, native configuration pipeline centered on **`taichu-config`**:

```text
+--------------------+     +--------------------+     +--------------------+
|  Taichu Studio UI |     |   taichu-studio    |     | Native JSON Config |
|  (Web Console +    |     |   CLI / MCP Server |     | (taichu-config.json|
|   Quick-Intent)    |     |   (11 MCP tools)   |     |  / Industry Preset)|
+---------+----------+     +---------+----------+     +---------+----------+
          |                          |                          | PUT /api/config
          +--------------------------+--------------------------+
                                     |
                                     v
                    +---------------------------------+
                    |         taichu-config           |
                    |  Schema: HyperSystemConfig      |
                    |  2 Boards x 4 Industry Scenarios|
                    |  Static Validator + Auto-Fixer  |
                    +----------------+----------------+
                                     |
          +--------------------------+--------------------------+
          |                          |                          |
          v                          v                          v
+-------------------+      +-------------------+      +-------------------+
|  .h1cfg Compact   |      |  DTS -> dtc ->    |      |  QEMU Launch      |
|  Binary (0x0002   |      |  .dtb Flattened   |      |  Script & Bundle  |
|  + CRC32 Header)  |      |  Device Tree      |      |  (6-9 artifacts)  |
+---------+---------+      +---------+---------+      +-------------------+
          |                          |
          +------------+-------------+
                       | (compile-time build.rs -> OUT_DIR/boot.h1cfg)
                       v
        +-----------------------------+
        |  taichu-kernel (EL2 Boot)   |
        |  Zero-serde #![no_std]      |
        |  CRC32 verify + decode      |
        +-----------------------------+
```

### 4.1 Static Safety Validator Rules

Before any `.h1cfg` or `.dtb` artifact is emitted, `taichu-config` enforces hard `Error`-level invariants (plus advisory `Warning` diagnostics), with optional 1-click resolution via `auto_fix_config`:
- **4 KiB Page Alignment:** All `MemoryRegion`, `PassthroughDevice` MMIO, and `IvshmemChannelConfig` sizes/bases must be `4096`-byte aligned (`size > 0`).
- **Physical Address (PA) Disjointness:** Hypervisor reserved RAM, VM memory regions, and IVSHMEM backing regions must never overlap in host physical memory.
- **Per-VM IPA Disjointness:** Within any single VM, RAM regions, passthrough MMIO windows, `Vdev` bus (`0x50_0000_0000`), and vPCI/IVSHMEM BARs must not overlap in `GuestPhysAddr` space.
- **CPU Core & Priority Integrity:** `vcpu_affinity` indices must fall within `0..platform.cpu_count`; dedicated/RT pinning checks warn or fail on conflicting exclusive core assignments; priorities must stay within `0..=254` (preserving `255` for `IDLE`).
- **IRQ Collision Detection:** Hardware passthrough SPIs (`32..=1019`) cannot be assigned to two VMs simultaneously or collide with hypervisor UART/SMMU/timer IRQs.
- **IVSHMEM Topology Integrity:** Every endpoint `vm_name` in an `IvshmemChannelConfig` must reference an existing VM with a unique `(VmId, vBDF)` pair.

### 4.2 `.h1cfg` Compact Binary Format

The `.h1cfg` binary container ([codec.rs](../vmm/crates/taichu-config/src/codec.rs)) allows `taichu-kernel` to boot directly from a self-contained, integrity-checked configuration with **zero `serde`, zero JSON, and zero `libfdt` or XML parser at EL2**:
- **16-Byte Little-Endian Header (`HyperConfigBlobHeader`):**
  - `0..4`: `magic` (`b"H1CF"`)
  - `4..6`: `version` (`u16 = 1`)
  - `6..8`: `flags` (`u16`, `H1CFG_FLAG_COMPACT_BIN = 0x0002` indicating native compact little-endian binary payload with ULEB128 varints)
  - `8..12`: `payload_len` (`u32`)
  - `12..16`: `crc32` (`u32`, IEEE CRC32 computed via `crc32fast` over header bytes `[0..12]` followed by `payload`)
- **Zero-`serde` Payload Verification:** `HyperConfigBlob::decode` (`verify_and_extract` + native `BinReader`) runs in `#![no_std]` (`alloc`) inside `taichu-kernel`, depending solely on `crc32fast`. Any bit-flip, invalid magic/version, or length truncation fails CRC32 verification immediately and halts EL2 bringup safely.

---

## 5. Built-In Board Presets & Board Porting Guide

### 5.1 Supported Built-In Board Presets

| Preset ID | Target Hardware / SoC | CPU Topology | Console UART | Interrupt Controller | Key Platform Characteristics |
| --- | --- | --- | --- | --- | --- |
| **`qemu-virt`** | QEMU ARM64 `virt` | 4× Cortex-A53 | PL011 @ `0x0900_0000` (IRQ 33, 24 MHz) | GICv3 (`GICD` + `GICR`) | CI & local verification preset; multi-VM + IVSHMEM topology. |
| **`atk-dlrk3588`** | ALIENTEK ATK-DLRK3588 | 4× Cortex-A55 + 4× Cortex-A76 | DW-8250 @ `0xfeb5_0000` (1.5 Mbaud) | GICv3 | Linux and FreeRTOS RAM boot on hardware. |

### 5.2 Board Porting Guide (Adding a New ARMv8-A SoC/Board)

A board port needs a trusted kernel profile and a review of the EL2 identity map, console, interrupt controller, memory reservations and device ownership. A configuration preset alone cannot enable hardware assignment.

1. **Gather Hardware Parameters:**
   - Extract physical CPU `MPIDR_EL1` affinities, RAM banks (`MemoryRegion`), UART type/base/`reg_shift`/clock/baud/IRQ, GIC (`GICD`/`GICR`/`GITS` bases and sizes), Generic Timer PPIs, and optional `SMMUv3` base/IRQs from the vendor TRM or board DTS, and encode them into a `HyperSystemConfig` JSON or board preset.
2. **Define the Preset in `taichu-config`:**
   - Register a new `BoardPresetInfo` entry and `HyperSystemConfig` constructor in `vmm/crates/taichu-config/src/presets.rs` (gated under `std`).
   - Populate `default_sys_reg_acl` for any shared SoC clock/reset/power registers (e.g., CRU/PMUCRU equivalents) specifying exact `write_mask`, `set_only_mask`, `clear_only_mask`, and `cache_value` bitmasks.
   - Reserve hypervisor EL2 load/heap/page-table RAM in `hypervisor_reserved_ram` so the validator prevents VMs from overlapping EL2 memory.
3. **Validate & Generate Boot Artifacts:**
   - Run `taichu-studio cli validate` (or `cargo test -p taichu-config`) to verify zero PA/IPA/IRQ/CPU/alignment conflicts across all scenarios (`scenarios.rs`).
   - Export `.h1cfg`, `.dtb`, and launch scripts via `taichu-studio cli bundle` (automatically compiling DTS via `dtc`).
4. **Verify Boot & Isolation:**
   - First validate configuration parsing, MMU mappings, and vGICv3 routing using `taichu-arch` host tests (`cargo test`).
   - Boot `taichu-kernel` at EL2 via U-Boot (`booti`) or TF-A on the target board, confirming early `SerialConsole` output, CRC32 `.h1cfg` acceptance, Stage-2 isolation (faulting on unmapped MMIO probes), and Dom0/RTOS concurrent execution.
5. **Custom SoC Extensions (Only if Non-Standard Hardware):**
   - If the board requires a non-PL011/non-8250 UART or vendor-specific IOMMU (e.g., Rockchip IOMMU), implement and validate the relevant platform drivers before allowing the new devices in the kernel profile.
