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
4. **Deny-by-Default Hardware & MMIO Security:** Unmapped Stage-2 IPA ranges and unregistered MMIO traps fault cleanly back to the offending guest rather than falling through to physical MMIO access; SMMUv3 bypass is disabled by default.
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
|  |  - SMMUv3 Stream Table / Stage-2 Context Descriptor                   |  |
|  |  - Generic Timer, PL011/8250 UART (`SerialConsole`), vPSCI 1.0/1.1    |  |
|  +-----------------------------------------------------------------------+  |
+-----------------------------------------------------------------------------+
```

### 2.2 Crate Responsibilities

| Crate | Target / `no_std` | Core Responsibilities |
| --- | --- | --- |
| **`taichu-config`** | `#![no_std]` + `alloc` (zero `serde`; `std` enables presets/scenarios/autofix/exporters) | Canonical config schema ([schema.rs](../vmm/crates/taichu-config/src/schema.rs)), static safety/conflict validator, and compact binary `.h1cfg` codec (`H1CFG_FLAG_COMPACT_BIN = 0x0002`, `crc32fast` only in `no_std`); `std` provides two tested board presets, 4 industry scenarios, 1-click conflict auto-fixer, and DTS/DTB/QEMU exporters. |
| **`taichu-arch`** | `#![no_std]` + `alloc` (`std` feature for host tests) | ARMv8-A EL2 primitives ([lib.rs](../vmm/crates/taichu-arch/src/lib.rs)): typed addresses/IDs, EL2 boot & `VBAR_EL2` vectors, batched Stage-1/Stage-2 4KB MMU, GICv3/vGICv3, SMMUv3, timer, UARTs, vPSCI. |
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

- **Compile-Time Address Discipline:**
  - `PhysAddr(u64)`: Host physical address (PA) in SoC physical space.
  - `VirtAddr(u64)`: EL2 Stage-1 hypervisor virtual address (VA).
  - `GuestPhysAddr(u64)`: Guest intermediate physical address (IPA) translated by Stage-2.
  - Arithmetic helpers enforce `PAGE_SIZE = 4096` (`PAGE_SHIFT = 12`) alignment and overflow checks (`checked_add`, `align_up`, `is_aligned`), preventing PA/IPA/VA aliasing at compile time.
- **EL2 Stage-1 W^X Segmentation:**
  `taichu-kernel`'s linker script and Stage-1 `MmuMapper` enforce strict section permissions:
  - `.text` / `.vectors`: `RX` (Execute, Read-Only, `PXN=0` / `UXN=1` as applicable).
  - `.rodata`: `RO` + `XN` (Read-Only, Execute-Never).
  - `.data` / `.bss` / per-CPU stacks / page-table pools: `RW` + `XN` (Read-Write, Execute-Never).
  - Hardware MMIO (`UART`, `GICD`, `GICR`, `SMMUv3`, `CRU`): `Device-nGnRnE` + `XN`.
- **Stage-2 IPA → PA Translation:**
  - 4KB granule, 3-level or 4-level page tables determined by physical address range (`ID_AA64MMFR0_EL1.PARange`), configured via `VTCR_EL2` (`TG0=4K`, `SH0=IS`, `ORGN0/IRGN0=WBWA`).
  - Each VM receives a unique hardware **VMID** written into `VTTBR_EL2[63:48]` alongside its root Stage-2 table `PhysAddr`.
  - Granular attributes per region (`S2AP` R/W/RW, `MemAttr` Normal WB vs. Device-nGnRnE, `AF`, `SH`, `XN`) with explicit `tlbi vmalls12e1is` + `dsb ish` + `isb` on unmap/update.
  - Page-table frames come from a bounded pre-allocated `FrameAllocator` pool sized statically during boot—eliminating runtime heap exhaustion during guest execution.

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

### 3.3 DMA Isolation (`SMMUv3`)

- **Stream Table & Stage-2 Contexts (`smmuv3.rs`):** Maps PCIe Requester IDs / SoC Stream IDs (`StreamID`) via Linear or 2-level Stream Table Entries (`STE`) directly to the owning VM's Stage-2 translation table (`S2TTB`) and `S2VMID`.
- **Default-Deny DMA Posture:** `CR0`/`GBPA` configures **bypass disabled** (`disable_bypass = true` equivalent) so unassigned DMA masters fault rather than accessing arbitrary physical RAM.
- **Command & Event Queue Synchronization:** Bounded lock-free producer/consumer ring indices with explicit `CMD_SYNC` barriers and `EVTQ` fault reporting tagged by `StreamID` and `VmId`.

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

Porting Taichu to a new ARMv8-A board requires **zero changes to `taichu-core` or `taichu-kernel` logic** when the SoC uses standard GICv2/v3, ARM Generic Timer, PL011/8250 UART, and optional SMMUv3:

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
   - If the board requires a non-PL011/non-8250 UART or vendor-specific IOMMU (e.g., Rockchip IOMMU), implement `taichu_arch::uart::SerialConsole` or the IOMMU trait in `taichu-arch`, keeping `taichu-core` completely board-agnostic.
