// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

use crate::error::ConfigError;
use crate::schema::{
    BootMetadata, GicConfig, GicVersion, HardwarePlatform, HyperSystemConfig, IvshmemChannelConfig,
    IvshmemPeer, MemAttr, MemoryRegion, PassthroughDevice, PciHostRange, PciPassthroughConfig,
    SchedPolicy, SmmuConfig, SysRegAcl, TimerIrqs, UartConfig, UartKind, VirtioDeviceConfig,
    VirtioDeviceKind, VmConfig, VmOsImages, VmType,
};

/// Magic bytes identifying a Taichu binary configuration blob (`.h1cfg`).
pub const H1CFG_MAGIC: [u8; 4] = *b"H1CF";

/// Current `.h1cfg` binary container format version.
pub const H1CFG_VERSION: u16 = 1;

/// Fixed 16-byte little-endian header size for `.h1cfg`.
pub const H1CFG_HEADER_LEN: usize = 16;

/// Flag indicating native compact little-endian binary payload.
pub const H1CFG_FLAG_COMPACT_BIN: u16 = 0x0002;

/// Limit upfront allocation for variable-size records until their contents
/// are parsed. Fixed-width lists are checked against the full input first.
const MAX_PREALLOC_BYTES: usize = 16 * 1024;

/// Minimum wire byte length of a serialized `VmConfig` (all strings/vecs empty).
const MIN_VM_CONFIG_BYTES: usize = 101;

/// Fixed 16-byte header of a `.h1cfg` binary configuration blob.
///
/// Wire layout (little-endian):
/// - `0..4`: `magic` (`b"H1CF"`)
/// - `4..6`: `version` (`u16`)
/// - `6..8`: `flags` (`u16`, `H1CFG_FLAG_COMPACT_BIN = 0x0002`)
/// - `8..12`: `payload_len` (`u32`)
/// - `12..16`: `crc32` (`u32`, IEEE CRC32 over bytes `0..12` followed by `payload`)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperConfigBlobHeader {
    pub magic: [u8; 4],
    pub version: u16,
    pub flags: u16,
    pub payload_len: u32,
    pub crc32: u32,
}

/// Deterministic, CRC32-protected `.h1cfg` binary configuration codec (`#![no_std]`, zero `serde`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HyperConfigBlob {
    pub header: HyperConfigBlobHeader,
    pub payload: Vec<u8>,
}

// The EL2 heap is fixed. Diagnostics must also be fallible when earlier
// fields have consumed nearly all available memory.
#[cold]
fn serialization_error(args: fmt::Arguments<'_>) -> ConfigError {
    struct Message(String);
    impl fmt::Write for Message {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0.try_reserve(s.len()).map_err(|_| fmt::Error)?;
            self.0.push_str(s);
            Ok(())
        }
    }
    let mut message = Message(String::new());
    match fmt::write(&mut message, args) {
        Ok(()) => ConfigError::Serialization(message.0),
        Err(_) => ConfigError::AllocationFailed,
    }
}

#[cold]
fn err_ser(msg: &'static str) -> ConfigError {
    serialization_error(format_args!("{msg}"))
}

#[cold]
#[inline(never)]
fn err_invalid_tag(kind: &'static str, tag: u8) -> ConfigError {
    serialization_error(format_args!("invalid {kind} {tag}"))
}

#[cold]
#[inline(never)]
fn err_unsupported_flags(flags: u16) -> ConfigError {
    serialization_error(format_args!(
        "unsupported .h1cfg payload flags: 0x{flags:04x} (expected 0x{H1CFG_FLAG_COMPACT_BIN:04x})"
    ))
}

impl HyperConfigBlob {
    /// Parses the 16-byte header without allocating.
    #[inline]
    pub fn parse_header(bytes: &[u8]) -> Result<HyperConfigBlobHeader, ConfigError> {
        if bytes.len() < H1CFG_HEADER_LEN {
            return Err(ConfigError::TruncatedBlob);
        }
        let magic: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
        if magic != H1CFG_MAGIC {
            return Err(ConfigError::InvalidMagic);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != H1CFG_VERSION {
            return Err(ConfigError::UnsupportedVersion(version));
        }
        let flags = u16::from_le_bytes([bytes[6], bytes[7]]);
        let payload_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let crc32 = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);

        Ok(HyperConfigBlobHeader {
            magic,
            version,
            flags,
            payload_len,
            crc32,
        })
    }

    /// Verifies header bounds, CRC32 and the supported payload format before
    /// returning the zero-copy slice. Use [`Self::parse_header`] for inspection.
    #[inline]
    pub fn verify_and_extract(bytes: &[u8]) -> Result<(HyperConfigBlobHeader, &[u8]), ConfigError> {
        let header = Self::parse_header(bytes)?;
        let payload_len =
            usize::try_from(header.payload_len).map_err(|_| ConfigError::TruncatedBlob)?;
        let expected_total = H1CFG_HEADER_LEN
            .checked_add(payload_len)
            .ok_or(ConfigError::TruncatedBlob)?;
        if bytes.len() != expected_total {
            return Err(ConfigError::TruncatedBlob);
        }
        let payload = &bytes[H1CFG_HEADER_LEN..expected_total];
        let actual_crc = compute_blob_crc32(&bytes[..12], payload);
        if actual_crc != header.crc32 {
            return Err(ConfigError::CrcMismatch {
                expected: header.crc32,
                actual: actual_crc,
            });
        }
        if header.flags != H1CFG_FLAG_COMPACT_BIN {
            return Err(err_unsupported_flags(header.flags));
        }
        Ok((header, payload))
    }

    /// Encodes a [`HyperSystemConfig`] into a compact binary `.h1cfg` (`0x0002`) byte vector.
    pub fn encode(cfg: &HyperSystemConfig) -> Result<Vec<u8>, ConfigError> {
        let mut est_devices = 0usize;
        let mut est_acls = cfg.default_sys_reg_acl.len();
        for vm in &cfg.vms {
            est_devices +=
                vm.passthrough_devices.len() + vm.virtio_devices.len() + vm.pci_devices.len();
            for dev in &vm.passthrough_devices {
                est_acls += dev.sys_reg_acls.len();
            }
        }
        let est_cap = H1CFG_HEADER_LEN
            + 384
            + cfg.vms.len() * 224
            + est_devices * 96
            + est_acls * 56
            + cfg.ivshmem_channels.len() * 96;

        let mut out = Vec::with_capacity(est_cap);
        out.extend_from_slice(&[0u8; H1CFG_HEADER_LEN]);
        write_system_config(&mut BinWriter(&mut out), cfg);

        let payload_len: u32 = (out.len() - H1CFG_HEADER_LEN)
            .try_into()
            .map_err(|_| err_ser("payload exceeds u32 length"))?;

        out[0..4].copy_from_slice(&H1CFG_MAGIC);
        out[4..6].copy_from_slice(&H1CFG_VERSION.to_le_bytes());
        out[6..8].copy_from_slice(&H1CFG_FLAG_COMPACT_BIN.to_le_bytes());
        out[8..12].copy_from_slice(&payload_len.to_le_bytes());

        let crc = compute_blob_crc32(&out[..12], &out[H1CFG_HEADER_LEN..]);
        out[12..16].copy_from_slice(&crc.to_le_bytes());
        Ok(out)
    }

    /// Verifies CRC32 and decodes a compact binary `.h1cfg` (`0x0002`) blob in `#![no_std]`.
    #[inline]
    pub fn decode(bytes: &[u8]) -> Result<HyperSystemConfig, ConfigError> {
        let (_, payload) = Self::verify_and_extract(bytes)?;
        let mut reader = BinReader::new(payload);
        let cfg = read_system_config(&mut reader)?;
        if !reader.is_eof() {
            return Err(err_ser("trailing bytes in compact .h1cfg payload"));
        }
        Ok(cfg)
    }
}

#[inline]
fn compute_blob_crc32(header_prefix: &[u8], payload: &[u8]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(header_prefix);
    hasher.update(payload);
    hasher.finalize()
}

/// Convenience wrapper for [`HyperConfigBlob::encode`].
#[inline]
pub fn encode_h1cfg(cfg: &HyperSystemConfig) -> Result<Vec<u8>, ConfigError> {
    HyperConfigBlob::encode(cfg)
}

/// Convenience wrapper for [`HyperConfigBlob::decode`].
#[inline]
pub fn decode_h1cfg(bytes: &[u8]) -> Result<HyperSystemConfig, ConfigError> {
    HyperConfigBlob::decode(bytes)
}

// ============================================================================
// High-Speed Compact Binary Serializer / Deserializer (#![no_std] + alloc)
// ============================================================================

#[inline(always)]
fn put_u32_le(dst: &mut [u8], off: usize, v: u32) {
    dst[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[inline(always)]
fn put_u64_le(dst: &mut [u8], off: usize, v: u64) {
    dst[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[inline(always)]
fn get_u32_le(src: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([src[off], src[off + 1], src[off + 2], src[off + 3]])
}

#[inline(always)]
fn get_u64_le(src: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        src[off],
        src[off + 1],
        src[off + 2],
        src[off + 3],
        src[off + 4],
        src[off + 5],
        src[off + 6],
        src[off + 7],
    ])
}

#[inline(always)]
fn decode_bool_byte(b: u8) -> Result<bool, ConfigError> {
    match b {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(err_invalid_tag("bool byte", other)),
    }
}

struct BinWriter<'a>(&'a mut Vec<u8>);

impl BinWriter<'_> {
    #[inline(always)]
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }

    #[inline(always)]
    fn bool(&mut self, v: bool) {
        self.0.push(u8::from(v));
    }

    #[inline(always)]
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }

    #[inline(always)]
    fn bytes(&mut self, b: &[u8]) {
        self.0.extend_from_slice(b);
    }

    #[inline(always)]
    fn varint(&mut self, v: usize) {
        if v < 0x80 {
            self.0.push(v as u8);
            return;
        }
        self.varint_slow(v);
    }

    #[cold]
    #[inline(never)]
    fn varint_slow(&mut self, mut v: usize) {
        while v >= 0x80 {
            self.0.push(((v as u8) & 0x7F) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }

    #[inline(always)]
    fn str(&mut self, s: &str) {
        let bytes = s.as_bytes();
        self.varint(bytes.len());
        if !bytes.is_empty() {
            self.0.extend_from_slice(bytes);
        }
    }

    #[inline(always)]
    fn opt_str(&mut self, s: &Option<String>) {
        match s {
            Some(v) => {
                self.u8(1);
                self.str(v);
            }
            None => self.u8(0),
        }
    }

    #[inline(always)]
    fn opt_u32(&mut self, v: Option<u32>) {
        match v {
            Some(x) => {
                let mut buf = [0u8; 5];
                buf[0] = 1;
                put_u32_le(&mut buf, 1, x);
                self.bytes(&buf);
            }
            None => self.u8(0),
        }
    }

    #[inline(always)]
    fn opt_u64(&mut self, v: Option<u64>) {
        match v {
            Some(x) => {
                let mut buf = [0u8; 9];
                buf[0] = 1;
                put_u64_le(&mut buf, 1, x);
                self.bytes(&buf);
            }
            None => self.u8(0),
        }
    }

    #[inline]
    fn slice_u32(&mut self, items: &[u32]) {
        self.varint(items.len());
        if items.is_empty() {
            return;
        }
        self.0.reserve(items.len() * 4);
        for &v in items {
            self.0.extend_from_slice(&v.to_le_bytes());
        }
    }

    #[inline]
    fn slice_u64(&mut self, items: &[u64]) {
        self.varint(items.len());
        if items.is_empty() {
            return;
        }
        self.0.reserve(items.len() * 8);
        for &v in items {
            self.0.extend_from_slice(&v.to_le_bytes());
        }
    }

    #[inline(always)]
    fn slice<T>(&mut self, items: &[T], mut f: impl FnMut(&mut Self, &T)) {
        self.varint(items.len());
        for item in items {
            f(self, item);
        }
    }
}

struct BinReader<'a> {
    rem: &'a [u8],
}

fn decoded_vec<T>(capacity: usize) -> Result<Vec<T>, ConfigError> {
    let mut out = Vec::new();
    out.try_reserve_exact(capacity)
        .map_err(|_| ConfigError::AllocationFailed)?;
    Ok(out)
}

impl<'a> BinReader<'a> {
    #[inline(always)]
    fn new(buf: &'a [u8]) -> Self {
        Self { rem: buf }
    }

    #[inline(always)]
    fn is_eof(&self) -> bool {
        self.rem.is_empty()
    }

    #[inline(always)]
    fn take(&mut self, n: usize) -> Result<&'a [u8], ConfigError> {
        if n > self.rem.len() {
            return Err(ConfigError::TruncatedBlob);
        }
        let (head, rest) = self.rem.split_at(n);
        self.rem = rest;
        Ok(head)
    }

    #[inline(always)]
    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], ConfigError> {
        if self.rem.len() < N {
            return Err(ConfigError::TruncatedBlob);
        }
        let (head, rest) = self.rem.split_at(N);
        self.rem = rest;
        let mut arr = [0u8; N];
        arr.copy_from_slice(head);
        Ok(arr)
    }

    #[inline(always)]
    fn u8(&mut self) -> Result<u8, ConfigError> {
        let (&b, rest) = self.rem.split_first().ok_or(ConfigError::TruncatedBlob)?;
        self.rem = rest;
        Ok(b)
    }

    #[inline(always)]
    fn bool(&mut self) -> Result<bool, ConfigError> {
        decode_bool_byte(self.u8()?)
    }

    #[inline(always)]
    fn u16(&mut self) -> Result<u16, ConfigError> {
        Ok(u16::from_le_bytes(self.take_array::<2>()?))
    }

    #[inline(always)]
    fn u32(&mut self) -> Result<u32, ConfigError> {
        Ok(u32::from_le_bytes(self.take_array::<4>()?))
    }

    #[inline(always)]
    fn u64(&mut self) -> Result<u64, ConfigError> {
        Ok(u64::from_le_bytes(self.take_array::<8>()?))
    }

    #[inline(always)]
    fn varint(&mut self) -> Result<usize, ConfigError> {
        let first = self.u8()?;
        if first < 0x80 {
            return Ok(first as usize);
        }
        self.varint_slow(first)
    }

    #[cold]
    #[inline(never)]
    fn varint_slow(&mut self, first: u8) -> Result<usize, ConfigError> {
        let mut val = (first & 0x7F) as u64;
        let mut shift = 7u32;
        for _ in 0..4 {
            let byte = self.u8()?;
            // Payload length is u32, so the 5th ULEB128 byte (shift == 28) may only carry
            // 4 value bits (0..=0x0F) and must NOT set the continuation bit (0x80).
            if shift == 28 && byte > 0x0F {
                return Err(err_ser("varint overflow"));
            }
            val |= ((byte & 0x7F) as u64) << shift;
            if (byte & 0x80) == 0 {
                return usize::try_from(val).map_err(|_| err_ser("varint overflow"));
            }
            shift += 7;
        }
        Err(err_ser("varint overflow"))
    }

    #[inline]
    fn str(&mut self) -> Result<String, ConfigError> {
        let len = self.varint()?;
        if len == 0 {
            return Ok(String::new());
        }
        let bytes = self.take(len)?;
        let s = core::str::from_utf8(bytes).map_err(|_| err_ser("invalid UTF-8 string"))?;
        let mut out = String::new();
        out.try_reserve_exact(len)
            .map_err(|_| ConfigError::AllocationFailed)?;
        out.push_str(s);
        Ok(out)
    }

    #[inline]
    fn opt_str(&mut self) -> Result<Option<String>, ConfigError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.str()?)),
            other => Err(err_invalid_tag("option tag", other)),
        }
    }

    #[inline]
    fn opt_u32(&mut self) -> Result<Option<u32>, ConfigError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u32()?)),
            other => Err(err_invalid_tag("option tag", other)),
        }
    }

    #[inline]
    fn opt_u64(&mut self) -> Result<Option<u64>, ConfigError> {
        match self.u8()? {
            0 => Ok(None),
            1 => Ok(Some(self.u64()?)),
            other => Err(err_invalid_tag("option tag", other)),
        }
    }

    #[inline]
    fn vec_u32(&mut self) -> Result<Vec<u32>, ConfigError> {
        let count = self.varint()?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let byte_len = count.checked_mul(4).ok_or(ConfigError::TruncatedBlob)?;
        let raw = self.take(byte_len)?;
        let mut out = decoded_vec(count)?;
        for chunk in raw.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }

    #[inline]
    fn vec_u64(&mut self) -> Result<Vec<u64>, ConfigError> {
        let count = self.varint()?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let byte_len = count.checked_mul(8).ok_or(ConfigError::TruncatedBlob)?;
        let raw = self.take(byte_len)?;
        let mut out = decoded_vec(count)?;
        for chunk in raw.chunks_exact(8) {
            out.push(u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]));
        }
        Ok(out)
    }

    #[inline]
    fn vec<T>(
        &mut self,
        min_elem_bytes: usize,
        mut f: impl FnMut(&mut Self) -> Result<T, ConfigError>,
    ) -> Result<Vec<T>, ConfigError> {
        let count = self.varint()?;
        if count == 0 {
            return Ok(Vec::new());
        }
        let min_total = count
            .checked_mul(min_elem_bytes)
            .ok_or(ConfigError::TruncatedBlob)?;
        if min_total > self.rem.len() {
            return Err(ConfigError::TruncatedBlob);
        }
        let max_initial = (MAX_PREALLOC_BYTES / core::mem::size_of::<T>().max(1)).max(1);
        let mut out = decoded_vec(count.min(max_initial))?;
        for _ in 0..count {
            if out.len() == out.capacity() {
                let additional = out.len().min(count - out.len());
                out.try_reserve_exact(additional)
                    .map_err(|_| ConfigError::AllocationFailed)?;
            }
            out.push(f(self)?);
        }
        Ok(out)
    }
}

#[inline]
fn write_mem_region(w: &mut BinWriter<'_>, r: &MemoryRegion) {
    w.str(&r.name);
    let mut buf = [0u8; 26];
    put_u64_le(&mut buf, 0, r.guest_ipa);
    put_u64_le(&mut buf, 8, r.host_pa);
    put_u64_le(&mut buf, 16, r.size);
    buf[24] = match r.attr {
        MemAttr::NormalWriteBack => 0,
        MemAttr::NormalNonCacheable => 1,
        MemAttr::Device => 2,
    };
    buf[25] = u8::from(r.read_only);
    w.bytes(&buf);
}

#[inline]
fn read_mem_region(r: &mut BinReader<'_>) -> Result<MemoryRegion, ConfigError> {
    let name = r.str()?;
    let raw = r.take_array::<26>()?;
    let attr = match raw[24] {
        0 => MemAttr::NormalWriteBack,
        1 => MemAttr::NormalNonCacheable,
        2 => MemAttr::Device,
        other => return Err(err_invalid_tag("MemAttr", other)),
    };
    let read_only = decode_bool_byte(raw[25])?;
    Ok(MemoryRegion {
        name,
        guest_ipa: get_u64_le(&raw, 0),
        host_pa: get_u64_le(&raw, 8),
        size: get_u64_le(&raw, 16),
        attr,
        read_only,
    })
}

#[inline]
fn write_acl(w: &mut BinWriter<'_>, a: &SysRegAcl) {
    w.str(&a.name);
    let mut buf = [0u8; 40];
    put_u64_le(&mut buf, 0, a.reg_addr);
    put_u64_le(&mut buf, 8, a.write_mask);
    put_u64_le(&mut buf, 16, a.set_only_mask);
    put_u64_le(&mut buf, 24, a.clear_only_mask);
    put_u64_le(&mut buf, 32, a.cache_value);
    w.bytes(&buf);
}

#[inline]
fn read_acl(r: &mut BinReader<'_>) -> Result<SysRegAcl, ConfigError> {
    let name = r.str()?;
    let raw = r.take_array::<40>()?;
    Ok(SysRegAcl {
        name,
        reg_addr: get_u64_le(&raw, 0),
        write_mask: get_u64_le(&raw, 8),
        set_only_mask: get_u64_le(&raw, 16),
        clear_only_mask: get_u64_le(&raw, 24),
        cache_value: get_u64_le(&raw, 32),
    })
}

fn write_system_config(w: &mut BinWriter<'_>, cfg: &HyperSystemConfig) {
    w.str(&cfg.signature);
    w.u32(cfg.revision);
    w.str(&cfg.board_name);
    w.u32(cfg.tick_rate_hz);
    w.u32(cfg.debug_level);

    let p = &cfg.platform;
    w.str(&p.compatible);
    w.str(&p.cpu_compatible);
    w.u32(p.cpu_count);
    w.slice_u64(&p.cpu_mpidrs);
    w.slice(&p.ram_regions, write_mem_region);

    let mut uart_buf = [0u8; 31];
    uart_buf[0] = match p.uart.kind {
        UartKind::Pl011 => 0,
        UartKind::Dw8250 => 1,
        UartKind::Ns16550 => 2,
    };
    put_u64_le(&mut uart_buf, 1, p.uart.base_addr);
    put_u64_le(&mut uart_buf, 9, p.uart.size);
    put_u32_le(&mut uart_buf, 17, p.uart.irq);
    put_u32_le(&mut uart_buf, 21, p.uart.clock_hz);
    put_u32_le(&mut uart_buf, 25, p.uart.baud_rate);
    uart_buf[29] = p.uart.reg_shift;
    uart_buf[30] = p.uart.reg_io_width;
    w.bytes(&uart_buf);

    let mut gic_buf = [0u8; 105];
    gic_buf[0] = match p.gic.version {
        GicVersion::V2 => 0,
        GicVersion::V3 => 1,
        GicVersion::V4 => 2,
    };
    put_u64_le(&mut gic_buf, 1, p.gic.gicd_base);
    put_u64_le(&mut gic_buf, 9, p.gic.gicd_size);
    put_u64_le(&mut gic_buf, 17, p.gic.gicr_base);
    put_u64_le(&mut gic_buf, 25, p.gic.gicr_size);
    put_u64_le(&mut gic_buf, 33, p.gic.gits_base);
    put_u64_le(&mut gic_buf, 41, p.gic.gits_size);
    put_u64_le(&mut gic_buf, 49, p.gic.gicc_base);
    put_u64_le(&mut gic_buf, 57, p.gic.gicc_size);
    put_u64_le(&mut gic_buf, 65, p.gic.gich_base);
    put_u64_le(&mut gic_buf, 73, p.gic.gich_size);
    put_u64_le(&mut gic_buf, 81, p.gic.gicv_base);
    put_u64_le(&mut gic_buf, 89, p.gic.gicv_size);
    put_u32_le(&mut gic_buf, 97, p.gic.maintenance_irq);
    put_u32_le(&mut gic_buf, 101, p.gic.max_spi_irq);
    w.bytes(&gic_buf);

    let mut timer_buf = [0u8; 16];
    put_u32_le(&mut timer_buf, 0, p.timer.phys_secure);
    put_u32_le(&mut timer_buf, 4, p.timer.phys_nonsecure);
    put_u32_le(&mut timer_buf, 8, p.timer.virt);
    put_u32_le(&mut timer_buf, 12, p.timer.hyp);
    w.bytes(&timer_buf);

    match &p.smmu {
        Some(s) => {
            w.u8(1);
            w.str(&s.compatible);
            w.u64(s.base_addr);
            w.u64(s.size);
            w.slice_u32(&s.irqs);
        }
        None => w.u8(0),
    }

    w.slice(&p.pci_ranges, |w, pr| {
        let mut pr_buf = [0u8; 34];
        pr_buf[0] = pr.bus_start;
        pr_buf[1] = pr.bus_end;
        put_u64_le(&mut pr_buf, 2, pr.cfg_base);
        put_u64_le(&mut pr_buf, 10, pr.cfg_size);
        put_u64_le(&mut pr_buf, 18, pr.apb_base);
        put_u64_le(&mut pr_buf, 26, pr.apb_size);
        w.bytes(&pr_buf);
        w.slice(&pr.bar_spaces, write_mem_region);
        w.slice(&pr.bridge_bdfs, |w, s| w.str(s));
    });
    w.u64(p.vdev_bus_base);
    w.u64(p.vdev_bus_size);

    w.slice(&cfg.hypervisor_reserved_ram, write_mem_region);

    w.slice(&cfg.vms, |w, vm| {
        w.u16(vm.id);
        w.str(&vm.name);
        let mut vm_hdr = [0u8; 16];
        vm_hdr[0] = vm.vm_type as u8;
        vm_hdr[1] = u8::from(vm.real_time);
        vm_hdr[2] = u8::from(vm.one_to_one_map);
        put_u32_le(&mut vm_hdr, 3, vm.priority);
        vm_hdr[7] = vm.sched_policy as u8;
        put_u32_le(&mut vm_hdr, 8, vm.time_slice_us);
        put_u32_le(&mut vm_hdr, 12, vm.vcpu_count);
        w.bytes(&vm_hdr);
        w.slice_u32(&vm.vcpu_affinity);
        w.bool(vm.exclusive_cpus);
        w.slice(&vm.memory, write_mem_region);
        w.slice(&vm.passthrough_devices, |w, d| {
            w.str(&d.name);
            w.str(&d.compatible);
            w.slice(&d.mmio_regions, write_mem_region);
            w.slice_u32(&d.irqs);
            w.slice(&d.sys_reg_acls, write_acl);
        });
        w.slice(&vm.pci_devices, |w, pci| {
            w.str(&pci.bdf);
            w.opt_str(&pci.vbdf);
            w.str(&pci.description);
            w.slice_u32(&pci.iommu_stream_ids);
            w.slice_u32(&pci.irqs);
        });
        w.slice(&vm.virtio_devices, |w, vd| {
            w.str(&vd.name);
            w.u8(match vd.kind {
                VirtioDeviceKind::Blk => 0,
                VirtioDeviceKind::Net => 1,
                VirtioDeviceKind::Console => 2,
                VirtioDeviceKind::Rng => 3,
                VirtioDeviceKind::Gpu => 4,
            });
            w.str(&vd.backend_path);
            w.opt_u64(vd.mmio_base);
            w.opt_u32(vd.irq);
            w.opt_str(&vd.mac_addr);
        });
        w.slice_u32(&vm.extra_irqs);
        w.bool(vm.virtual_pl011);

        w.str(&vm.os_images.os_name);
        w.str(&vm.os_images.bootargs);
        let mut img_buf = [0u8; 72];
        put_u64_le(&mut img_buf, 0, vm.os_images.kernel_load_pa);
        put_u64_le(&mut img_buf, 8, vm.os_images.kernel_entry_ipa);
        put_u64_le(&mut img_buf, 16, vm.os_images.kernel_size);
        put_u64_le(&mut img_buf, 24, vm.os_images.dtb_load_pa);
        put_u64_le(&mut img_buf, 32, vm.os_images.dtb_entry_ipa);
        put_u64_le(&mut img_buf, 40, vm.os_images.dtb_size);
        put_u64_le(&mut img_buf, 48, vm.os_images.ramdisk_load_pa);
        put_u64_le(&mut img_buf, 56, vm.os_images.ramdisk_entry_ipa);
        put_u64_le(&mut img_buf, 64, vm.os_images.ramdisk_size);
        w.bytes(&img_buf);
    });

    w.slice(&cfg.ivshmem_channels, |w, ch| {
        w.str(&ch.name);
        w.u64(ch.phys_addr);
        w.u64(ch.size);
        w.slice(&ch.peers, |w, peer| {
            w.str(&peer.vm_name);
            w.str(&peer.bdf);
        });
    });

    w.slice(&cfg.default_sys_reg_acl, write_acl);

    w.u64(cfg.boot_metadata.load_addr);
    w.str(&cfg.boot_metadata.load_path);
    w.str(&cfg.boot_metadata.bootarg_node);
}

fn read_system_config(r: &mut BinReader<'_>) -> Result<HyperSystemConfig, ConfigError> {
    let signature = r.str()?;
    let revision = r.u32()?;
    let board_name = r.str()?;
    let tick_rate_hz = r.u32()?;
    let debug_level = r.u32()?;

    let compatible = r.str()?;
    let cpu_compatible = r.str()?;
    let cpu_count = r.u32()?;
    let cpu_mpidrs = r.vec_u64()?;
    let ram_regions = r.vec(27, read_mem_region)?;

    let uart_raw = r.take_array::<31>()?;
    let uart = UartConfig {
        kind: match uart_raw[0] {
            0 => UartKind::Pl011,
            1 => UartKind::Dw8250,
            2 => UartKind::Ns16550,
            other => return Err(err_invalid_tag("UartKind", other)),
        },
        base_addr: get_u64_le(&uart_raw, 1),
        size: get_u64_le(&uart_raw, 9),
        irq: get_u32_le(&uart_raw, 17),
        clock_hz: get_u32_le(&uart_raw, 21),
        baud_rate: get_u32_le(&uart_raw, 25),
        reg_shift: uart_raw[29],
        reg_io_width: uart_raw[30],
    };

    let gic_raw = r.take_array::<105>()?;
    let gic = GicConfig {
        version: match gic_raw[0] {
            0 => GicVersion::V2,
            1 => GicVersion::V3,
            2 => GicVersion::V4,
            other => return Err(err_invalid_tag("GicVersion", other)),
        },
        gicd_base: get_u64_le(&gic_raw, 1),
        gicd_size: get_u64_le(&gic_raw, 9),
        gicr_base: get_u64_le(&gic_raw, 17),
        gicr_size: get_u64_le(&gic_raw, 25),
        gits_base: get_u64_le(&gic_raw, 33),
        gits_size: get_u64_le(&gic_raw, 41),
        gicc_base: get_u64_le(&gic_raw, 49),
        gicc_size: get_u64_le(&gic_raw, 57),
        gich_base: get_u64_le(&gic_raw, 65),
        gich_size: get_u64_le(&gic_raw, 73),
        gicv_base: get_u64_le(&gic_raw, 81),
        gicv_size: get_u64_le(&gic_raw, 89),
        maintenance_irq: get_u32_le(&gic_raw, 97),
        max_spi_irq: get_u32_le(&gic_raw, 101),
    };

    let timer_raw = r.take_array::<16>()?;
    let timer = TimerIrqs {
        phys_secure: get_u32_le(&timer_raw, 0),
        phys_nonsecure: get_u32_le(&timer_raw, 4),
        virt: get_u32_le(&timer_raw, 8),
        hyp: get_u32_le(&timer_raw, 12),
    };

    let smmu = match r.u8()? {
        0 => None,
        1 => Some(SmmuConfig {
            compatible: r.str()?,
            base_addr: r.u64()?,
            size: r.u64()?,
            irqs: r.vec_u32()?,
        }),
        other => return Err(err_invalid_tag("smmu tag", other)),
    };

    let pci_ranges = r.vec(36, |r| {
        let raw = r.take_array::<34>()?;
        Ok(PciHostRange {
            bus_start: raw[0],
            bus_end: raw[1],
            cfg_base: get_u64_le(&raw, 2),
            cfg_size: get_u64_le(&raw, 10),
            apb_base: get_u64_le(&raw, 18),
            apb_size: get_u64_le(&raw, 26),
            bar_spaces: r.vec(27, read_mem_region)?,
            bridge_bdfs: r.vec(1, |r| r.str())?,
        })
    })?;

    let vdev_raw = r.take_array::<16>()?;
    let vdev_bus_base = get_u64_le(&vdev_raw, 0);
    let vdev_bus_size = get_u64_le(&vdev_raw, 8);

    let platform = HardwarePlatform {
        compatible,
        cpu_compatible,
        cpu_count,
        cpu_mpidrs,
        ram_regions,
        uart,
        gic,
        timer,
        smmu,
        pci_ranges,
        vdev_bus_base,
        vdev_bus_size,
    };

    let hypervisor_reserved_ram = r.vec(27, read_mem_region)?;

    let vms = r.vec(MIN_VM_CONFIG_BYTES, |r| {
        let id = r.u16()?;
        let name = r.str()?;
        let vm_hdr = r.take_array::<16>()?;
        let vm_type = match vm_hdr[0] {
            1 => VmType::Kernel,
            2 => VmType::Service,
            3 => VmType::User,
            other => return Err(err_invalid_tag("VmType", other)),
        };
        let real_time = decode_bool_byte(vm_hdr[1])?;
        let one_to_one_map = decode_bool_byte(vm_hdr[2])?;
        let priority = get_u32_le(&vm_hdr, 3);
        let sched_policy = match vm_hdr[7] {
            0 => SchedPolicy::StaticPriority,
            1 => SchedPolicy::RoundRobin,
            2 => SchedPolicy::RateMonotonic,
            other => return Err(err_invalid_tag("SchedPolicy", other)),
        };
        let time_slice_us = get_u32_le(&vm_hdr, 8);
        let vcpu_count = get_u32_le(&vm_hdr, 12);
        let vcpu_affinity = r.vec_u32()?;
        let exclusive_cpus = r.bool()?;
        let memory = r.vec(27, read_mem_region)?;
        let passthrough_devices = r.vec(5, |r| {
            Ok(PassthroughDevice {
                name: r.str()?,
                compatible: r.str()?,
                mmio_regions: r.vec(27, read_mem_region)?,
                irqs: r.vec_u32()?,
                sys_reg_acls: r.vec(41, read_acl)?,
            })
        })?;
        let pci_devices = r.vec(5, |r| {
            Ok(PciPassthroughConfig {
                bdf: r.str()?,
                vbdf: r.opt_str()?,
                description: r.str()?,
                iommu_stream_ids: r.vec_u32()?,
                irqs: r.vec_u32()?,
            })
        })?;
        let virtio_devices = r.vec(6, |r| {
            Ok(VirtioDeviceConfig {
                name: r.str()?,
                kind: match r.u8()? {
                    0 => VirtioDeviceKind::Blk,
                    1 => VirtioDeviceKind::Net,
                    2 => VirtioDeviceKind::Console,
                    3 => VirtioDeviceKind::Rng,
                    4 => VirtioDeviceKind::Gpu,
                    other => return Err(err_invalid_tag("VirtioDeviceKind", other)),
                },
                backend_path: r.str()?,
                mmio_base: r.opt_u64()?,
                irq: r.opt_u32()?,
                mac_addr: r.opt_str()?,
            })
        })?;
        let extra_irqs = r.vec_u32()?;
        let virtual_pl011 = r.bool()?;
        let os_name = r.str()?;
        let bootargs = r.str()?;
        let img_raw = r.take_array::<72>()?;
        let os_images = VmOsImages {
            os_name,
            bootargs,
            kernel_load_pa: get_u64_le(&img_raw, 0),
            kernel_entry_ipa: get_u64_le(&img_raw, 8),
            kernel_size: get_u64_le(&img_raw, 16),
            dtb_load_pa: get_u64_le(&img_raw, 24),
            dtb_entry_ipa: get_u64_le(&img_raw, 32),
            dtb_size: get_u64_le(&img_raw, 40),
            ramdisk_load_pa: get_u64_le(&img_raw, 48),
            ramdisk_entry_ipa: get_u64_le(&img_raw, 56),
            ramdisk_size: get_u64_le(&img_raw, 64),
        };

        Ok(VmConfig {
            id,
            name,
            vm_type,
            real_time,
            one_to_one_map,
            priority,
            sched_policy,
            time_slice_us,
            vcpu_count,
            vcpu_affinity,
            exclusive_cpus,
            memory,
            passthrough_devices,
            pci_devices,
            virtio_devices,
            extra_irqs,
            virtual_pl011,
            os_images,
        })
    })?;

    let ivshmem_channels = r.vec(18, |r| {
        Ok(IvshmemChannelConfig {
            name: r.str()?,
            phys_addr: r.u64()?,
            size: r.u64()?,
            peers: r.vec(2, |r| {
                Ok(IvshmemPeer {
                    vm_name: r.str()?,
                    bdf: r.str()?,
                })
            })?,
        })
    })?;

    let default_sys_reg_acl = r.vec(41, read_acl)?;

    let boot_metadata = BootMetadata {
        load_addr: r.u64()?,
        load_path: r.str()?,
        bootarg_node: r.str()?,
    };

    Ok(HyperSystemConfig {
        signature,
        revision,
        board_name,
        tick_rate_hz,
        debug_level,
        platform,
        hypervisor_reserved_ram,
        vms,
        ivshmem_channels,
        default_sys_reg_acl,
        boot_metadata,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    /// Helper that wraps an arbitrary raw payload in a valid CRC32 `.h1cfg` container.
    fn wrap_payload(flags: u16, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(H1CFG_HEADER_LEN + payload.len());
        out.extend_from_slice(&H1CFG_MAGIC);
        out.extend_from_slice(&H1CFG_VERSION.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0u8; 4]);
        out.extend_from_slice(payload);
        let crc = compute_blob_crc32(&out[..12], payload);
        out[12..16].copy_from_slice(&crc.to_le_bytes());
        out
    }

    #[test]
    fn no_std_roundtrip_default_config_and_minimal_vm() {
        let mut cfg = HyperSystemConfig::default();
        cfg.vms.push(VmConfig::default());
        let blob = encode_h1cfg(&cfg).expect("encode default");
        let decoded = decode_h1cfg(&blob).expect("decode default");
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn extraction_and_decode_agree_on_supported_formats() {
        let cfg = HyperSystemConfig::default();
        let encoded = encode_h1cfg(&cfg).unwrap();
        let (_, payload) = HyperConfigBlob::verify_and_extract(&encoded).unwrap();
        for flags in [0, 1, 3, 0x8002, 0xffff] {
            let blob = wrap_payload(flags, payload);
            assert_eq!(HyperConfigBlob::parse_header(&blob).unwrap().flags, flags);
            let err = HyperConfigBlob::verify_and_extract(&blob).unwrap_err();
            assert_eq!(err, err_unsupported_flags(flags));
            assert_eq!(decode_h1cfg(&blob), Err(err));
        }
    }

    #[test]
    fn no_std_decode_grows_past_initial_capacity_and_rejects_impossible_allocations() {
        assert_eq!(
            decoded_vec::<u64>(usize::MAX),
            Err(ConfigError::AllocationFailed)
        );
        let count = MAX_PREALLOC_BYTES / core::mem::size_of::<MemoryRegion>() * 2 + 1;
        let mut cfg = HyperSystemConfig::default();
        cfg.platform.ram_regions = (0..count)
            .map(|i| MemoryRegion::ram("内存", i as u64 * 4096, 4096))
            .collect();
        cfg.platform.cpu_mpidrs = vec![0, u64::MAX];
        cfg.vms.push(VmConfig {
            extra_irqs: vec![u32::MAX; 128],
            ..VmConfig::default()
        });
        let blob = encode_h1cfg(&cfg).unwrap();
        assert_eq!(decode_h1cfg(&blob).unwrap(), cfg);
    }

    #[test]
    fn no_std_varint_rejects_shift_overflow_and_overlong_encodings() {
        // 5-byte varint encoding u32::MAX (0xFFFF_FFFF) must succeed.
        let mut r = BinReader::new(&[0xFF, 0xFF, 0xFF, 0xFF, 0x0F]);
        assert_eq!(r.varint().unwrap(), u32::MAX as usize);
        assert!(r.is_eof());

        // 5th byte > 0x0F overflows u32 (and would silently truncate on 32-bit usize).
        let mut r_hi = BinReader::new(&[0x80, 0x80, 0x80, 0x80, 0x10]);
        assert!(matches!(r_hi.varint(), Err(ConfigError::Serialization(_))));

        // 11-byte varint (> 64 bits / > 10 bytes) must error cleanly without panic.
        let overlong = [
            0x80u8, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x01,
        ];
        let mut r_long = BinReader::new(&overlong);
        assert!(matches!(
            r_long.varint(),
            Err(ConfigError::Serialization(_))
        ));

        // Unterminated varint at EOF must return TruncatedBlob.
        let mut r_eof = BinReader::new(&[0x80, 0x80]);
        assert_eq!(r_eof.varint(), Err(ConfigError::TruncatedBlob));
    }

    #[test]
    fn no_std_rejects_oom_length_prefix_and_trailing_garbage() {
        // String length prefix claiming 0x7FFF_FFFF bytes in a tiny payload must fail before alloc.
        let blob_huge_str = wrap_payload(H1CFG_FLAG_COMPACT_BIN, &[0xFF, 0xFF, 0xFF, 0xFF, 0x07]);
        assert_eq!(
            decode_h1cfg(&blob_huge_str),
            Err(ConfigError::TruncatedBlob)
        );

        // Vec count claiming 1_000_000 elements when only 10 bytes remain must fail before alloc.
        let mut r = BinReader::new(&[0xC0, 0x84, 0x3D, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            r.vec::<u64>(8, |r| r.u64()),
            Err(ConfigError::TruncatedBlob)
        );
        let mut r32 = BinReader::new(&[0xC0, 0x84, 0x3D, 0, 0, 0, 0]);
        assert_eq!(r32.vec_u32(), Err(ConfigError::TruncatedBlob));

        // Trailing bytes inside CRC-valid payload must be rejected.
        let cfg = HyperSystemConfig::default();
        let valid_blob = encode_h1cfg(&cfg).unwrap();
        let mut payload_with_garbage = valid_blob[H1CFG_HEADER_LEN..].to_vec();
        payload_with_garbage.extend_from_slice(&[0xDE, 0xAD]);
        let garbage_blob = wrap_payload(H1CFG_FLAG_COMPACT_BIN, &payload_with_garbage);
        assert!(matches!(
            decode_h1cfg(&garbage_blob),
            Err(ConfigError::Serialization(_))
        ));

        // Trailing bytes appended after container must be rejected as TruncatedBlob.
        let mut extra_container = valid_blob;
        extra_container.push(0x00);
        assert_eq!(
            decode_h1cfg(&extra_container),
            Err(ConfigError::TruncatedBlob)
        );
    }

    #[test]
    fn no_std_rejects_invalid_enum_bool_option_and_utf8() {
        // Invalid UTF-8 string
        let bad_utf8 = wrap_payload(H1CFG_FLAG_COMPACT_BIN, &[2, 0xFF, 0xFE]);
        assert!(matches!(
            decode_h1cfg(&bad_utf8),
            Err(ConfigError::Serialization(_))
        ));

        // Invalid flags with valid CRC
        let bad_flags = wrap_payload(0x0001, &[]);
        assert!(matches!(
            decode_h1cfg(&bad_flags),
            Err(ConfigError::Serialization(_))
        ));

        // Invalid bool byte
        let mut r = BinReader::new(&[2]);
        assert!(matches!(r.bool(), Err(ConfigError::Serialization(_))));

        // Invalid option tag
        let mut r = BinReader::new(&[9]);
        assert!(matches!(r.opt_u32(), Err(ConfigError::Serialization(_))));

        // Corrupt an enum tag inside a valid encoded config (with recomputed CRC)
        let mut cfg = HyperSystemConfig::default();
        cfg.vms.push(VmConfig {
            virtio_devices: vec![VirtioDeviceConfig {
                name: "blk0".into(),
                kind: VirtioDeviceKind::Blk,
                backend_path: "disk.img".into(),
                mmio_base: None,
                irq: None,
                mac_addr: None,
            }],
            ..VmConfig::default()
        });
        let valid_blob = encode_h1cfg(&cfg).unwrap();
        let payload = &valid_blob[H1CFG_HEADER_LEN..];

        // Locate "blk0" in payload; immediately following byte is VirtioDeviceKind (0).
        let pos = payload
            .windows(4)
            .position(|w| w == b"blk0")
            .expect("blk0 present in payload");
        let mut corrupted = payload.to_vec();
        corrupted[pos + 4] = 99;
        let bad_enum_blob = wrap_payload(H1CFG_FLAG_COMPACT_BIN, &corrupted);
        assert!(matches!(
            decode_h1cfg(&bad_enum_blob),
            Err(ConfigError::Serialization(_))
        ));
    }
}
