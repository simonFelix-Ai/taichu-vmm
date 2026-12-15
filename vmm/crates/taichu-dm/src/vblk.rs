// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! VirtIO-Blk backend (`READ`, `WRITE`, `FLUSH`, `GET_ID`) over bounds-checked [`SplitVirtqueue`].
//!
//! Eliminates per-request heap allocations using zero-copy guest slice I/O for standard
//! single-data-buffer requests and a reusable scratch buffer for scatter-gather chains.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::virtqueue::{DescriptorChain, GuestMemoryMap, SplitVirtqueue, VirtqueueError};

/// Standard 512-byte VirtIO-Blk sector size.
pub const SECTOR_SIZE: usize = 512;

/// VirtIO-Blk request types (`virtio_blk_outhdr.type`).
pub const VIRTIO_BLK_T_IN: u32 = 0;
pub const VIRTIO_BLK_T_OUT: u32 = 1;
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;
pub const VIRTIO_BLK_T_GET_ID: u32 = 8;

/// VirtIO-Blk status codes written to the 1-byte status descriptor.
pub const VIRTIO_BLK_S_OK: u8 = 0;
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// VirtIO-Blk geometry and capacity configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioBlkConfig {
    pub capacity_sectors: u64,
    pub blk_size: u32,
    pub size_max: u32,
    pub seg_max: u32,
    pub read_only: bool,
}

/// Errors produced by [`BlockBackend`] implementations.
#[derive(Debug)]
pub enum BlockError {
    OutOfRange { sector: u64, sectors: usize },
    ReadOnly,
    Io(std::io::Error),
}

impl fmt::Display for BlockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OutOfRange { sector, sectors } => {
                write!(
                    f,
                    "block access out of range: sector={} count={}",
                    sector, sectors
                )
            }
            Self::ReadOnly => write!(f, "block device is read-only"),
            Self::Io(e) => write!(f, "block I/O error: {}", e),
        }
    }
}

impl std::error::Error for BlockError {}

impl From<std::io::Error> for BlockError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}

/// Storage backend trait implemented by [`MemoryBlockBackend`] and [`FileBlockBackend`].
pub trait BlockBackend {
    fn capacity_sectors(&self) -> u64;
    fn is_read_only(&self) -> bool;
    fn device_id(&self) -> &[u8; 20];
    fn read_sectors(&mut self, sector: u64, dst: &mut [u8]) -> Result<(), BlockError>;
    fn write_sectors(&mut self, sector: u64, src: &[u8]) -> Result<(), BlockError>;
    fn flush(&mut self) -> Result<(), BlockError>;
}

/// In-memory block storage backend (ideal for ramdisks and deterministic testing).
#[derive(Debug, Clone)]
pub struct MemoryBlockBackend {
    data: Vec<u8>,
    read_only: bool,
    id: [u8; 20],
}

impl MemoryBlockBackend {
    pub fn new(num_sectors: u64, read_only: bool, id_str: &str) -> Self {
        let mut id = [0u8; 20];
        let bytes = id_str.as_bytes();
        let n = bytes.len().min(20);
        id[..n].copy_from_slice(&bytes[..n]);
        Self {
            data: vec![0u8; (num_sectors as usize) * SECTOR_SIZE],
            read_only,
            id,
        }
    }

    pub fn from_bytes(data: Vec<u8>, read_only: bool, id_str: &str) -> Self {
        let mut padded = data;
        let rem = padded.len() % SECTOR_SIZE;
        if rem != 0 {
            padded.resize(padded.len() + (SECTOR_SIZE - rem), 0);
        }
        let mut id = [0u8; 20];
        let bytes = id_str.as_bytes();
        let n = bytes.len().min(20);
        id[..n].copy_from_slice(&bytes[..n]);
        Self {
            data: padded,
            read_only,
            id,
        }
    }
}

impl BlockBackend for MemoryBlockBackend {
    fn capacity_sectors(&self) -> u64 {
        (self.data.len() / SECTOR_SIZE) as u64
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn device_id(&self) -> &[u8; 20] {
        &self.id
    }

    #[inline]
    fn read_sectors(&mut self, sector: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        if dst.is_empty() || dst.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::OutOfRange { sector, sectors: 0 });
        }
        let sectors = dst.len() / SECTOR_SIZE;
        let byte_off_u64 = sector
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(BlockError::OutOfRange { sector, sectors })?;
        let byte_off = usize::try_from(byte_off_u64)
            .map_err(|_| BlockError::OutOfRange { sector, sectors })?;
        let end = byte_off
            .checked_add(dst.len())
            .ok_or(BlockError::OutOfRange { sector, sectors })?;
        if end > self.data.len() {
            return Err(BlockError::OutOfRange { sector, sectors });
        }
        dst.copy_from_slice(&self.data[byte_off..end]);
        Ok(())
    }

    #[inline]
    fn write_sectors(&mut self, sector: u64, src: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if src.is_empty() || src.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::OutOfRange { sector, sectors: 0 });
        }
        let sectors = src.len() / SECTOR_SIZE;
        let byte_off_u64 = sector
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(BlockError::OutOfRange { sector, sectors })?;
        let byte_off = usize::try_from(byte_off_u64)
            .map_err(|_| BlockError::OutOfRange { sector, sectors })?;
        let end = byte_off
            .checked_add(src.len())
            .ok_or(BlockError::OutOfRange { sector, sectors })?;
        if end > self.data.len() {
            return Err(BlockError::OutOfRange { sector, sectors });
        }
        self.data[byte_off..end].copy_from_slice(src);
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        Ok(())
    }
}

/// File-backed VirtIO-Blk storage backend (`std::fs::File`).
#[derive(Debug)]
pub struct FileBlockBackend {
    file: File,
    capacity_sectors: u64,
    read_only: bool,
    id: [u8; 20],
}

impl FileBlockBackend {
    pub fn open(path: impl AsRef<Path>, read_only: bool, id_str: &str) -> Result<Self, BlockError> {
        let file = OpenOptions::new().read(true).write(!read_only).open(path)?;
        let len = file.metadata()?.len();
        let mut id = [0u8; 20];
        let bytes = id_str.as_bytes();
        let n = bytes.len().min(20);
        id[..n].copy_from_slice(&bytes[..n]);
        Ok(Self {
            file,
            capacity_sectors: len / (SECTOR_SIZE as u64),
            read_only,
            id,
        })
    }
}

impl BlockBackend for FileBlockBackend {
    fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn device_id(&self) -> &[u8; 20] {
        &self.id
    }

    fn read_sectors(&mut self, sector: u64, dst: &mut [u8]) -> Result<(), BlockError> {
        if dst.is_empty() || dst.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::OutOfRange { sector, sectors: 0 });
        }
        let sectors = (dst.len() / SECTOR_SIZE) as u64;
        let end_sector = sector.checked_add(sectors).ok_or(BlockError::OutOfRange {
            sector,
            sectors: sectors as usize,
        })?;
        if end_sector > self.capacity_sectors {
            return Err(BlockError::OutOfRange {
                sector,
                sectors: sectors as usize,
            });
        }
        let byte_off = sector
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(BlockError::OutOfRange {
                sector,
                sectors: sectors as usize,
            })?;
        self.file.seek(SeekFrom::Start(byte_off))?;
        self.file.read_exact(dst)?;
        Ok(())
    }

    fn write_sectors(&mut self, sector: u64, src: &[u8]) -> Result<(), BlockError> {
        if self.read_only {
            return Err(BlockError::ReadOnly);
        }
        if src.is_empty() || src.len() % SECTOR_SIZE != 0 {
            return Err(BlockError::OutOfRange { sector, sectors: 0 });
        }
        let sectors = (src.len() / SECTOR_SIZE) as u64;
        let end_sector = sector.checked_add(sectors).ok_or(BlockError::OutOfRange {
            sector,
            sectors: sectors as usize,
        })?;
        if end_sector > self.capacity_sectors {
            return Err(BlockError::OutOfRange {
                sector,
                sectors: sectors as usize,
            });
        }
        let byte_off = sector
            .checked_mul(SECTOR_SIZE as u64)
            .ok_or(BlockError::OutOfRange {
                sector,
                sectors: sectors as usize,
            })?;
        self.file.seek(SeekFrom::Start(byte_off))?;
        self.file.write_all(src)?;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.file.sync_all()?;
        Ok(())
    }
}

/// Statistics tracked by [`VirtioBlkDevice`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlkStats {
    pub reads: u64,
    pub writes: u64,
    pub flushes: u64,
    pub get_ids: u64,
    pub errors: u64,
}

/// VirtIO-Blk request processor over a [`BlockBackend`].
pub struct VirtioBlkDevice<B: BlockBackend> {
    pub backend: B,
    pub config: VirtioBlkConfig,
    pub stats: BlkStats,
    scratch: Vec<u8>,
    reusable_chain: DescriptorChain,
}

impl<B: BlockBackend> VirtioBlkDevice<B> {
    pub fn new(backend: B) -> Self {
        let config = VirtioBlkConfig {
            capacity_sectors: backend.capacity_sectors(),
            blk_size: SECTOR_SIZE as u32,
            size_max: 65536,
            seg_max: 128,
            read_only: backend.is_read_only(),
        };
        Self {
            backend,
            config,
            stats: BlkStats::default(),
            scratch: Vec::with_capacity(4096),
            reusable_chain: DescriptorChain::new(),
        }
    }

    /// Processes up to `max_requests` pending VirtIO-Blk requests in `vq` with zero per-request
    /// heap allocations on the common single-buffer fast path.
    #[inline]
    pub fn process_available_batch(
        &mut self,
        vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
        max_requests: usize,
    ) -> Result<usize, VirtqueueError> {
        let Self {
            backend,
            config,
            stats,
            scratch,
            reusable_chain: chain,
        } = self;
        let max_io_bytes = (config.size_max as usize).saturating_mul(config.seg_max as usize);
        let capacity_sectors = backend.capacity_sectors();
        let mut processed = 0usize;

        while processed < max_requests && vq.pop_avail_into(mem, chain)? {
            processed += 1;
            let (req_type, sector) = if !chain.readable.is_empty() && chain.readable[0].len >= 16 {
                let hdr = mem.slice(chain.readable[0].gpa, 16)?;
                (
                    u32::from_le_bytes(hdr[0..4].try_into().unwrap()),
                    u64::from_le_bytes(hdr[8..16].try_into().unwrap()),
                )
            } else {
                let mut hdr = [0u8; 16];
                let mut filled = 0usize;
                for seg in chain.readable.iter() {
                    if filled >= 16 {
                        break;
                    }
                    let take = (seg.len as usize).min(16 - filled);
                    let src = mem.slice(seg.gpa, take)?;
                    hdr[filled..filled + take].copy_from_slice(src);
                    filled += take;
                }
                if filled < 16 {
                    let w_total = chain.total_writable_bytes();
                    if w_total >= 1 {
                        let _ = chain.write_at(mem, w_total - 1, &[VIRTIO_BLK_S_IOERR]);
                        vq.push_used(mem, chain.head_idx, 1)?;
                    } else {
                        vq.push_used(mem, chain.head_idx, 0)?;
                    }
                    stats.errors += 1;
                    continue;
                }
                (
                    u32::from_le_bytes(hdr[0..4].try_into().unwrap()),
                    u64::from_le_bytes(hdr[8..16].try_into().unwrap()),
                )
            };

            let writable_total = chain.total_writable_bytes();
            if writable_total < 1 {
                vq.push_used(mem, chain.head_idx, 0)?;
                stats.errors += 1;
                continue;
            }
            let data_writable_len = writable_total - 1;

            let (status, bytes_written) = match req_type {
                VIRTIO_BLK_T_IN => {
                    // Zero-copy fast path: `[data_seg, status_seg]`
                    if chain.writable.len() == 2 && chain.writable[1].len == 1 {
                        let data_seg = chain.writable[0];
                        let data_len = data_seg.len as usize;
                        if data_len == 0 || data_len > max_io_bytes {
                            stats.errors += 1;
                            (VIRTIO_BLK_S_IOERR, 1)
                        } else {
                            let dst = mem.slice_mut(data_seg.gpa, data_len)?;
                            if backend.read_sectors(sector, dst).is_ok() {
                                stats.reads += 1;
                                let status_gpa = chain.writable[1].gpa;
                                mem.slice_mut(status_gpa, 1)?[0] = VIRTIO_BLK_S_OK;
                                let used_len = data_seg.len.saturating_add(1);
                                vq.push_used(mem, chain.head_idx, used_len)?;
                                continue;
                            } else {
                                stats.errors += 1;
                                (VIRTIO_BLK_S_IOERR, 1)
                            }
                        }
                    } else if data_writable_len == 0
                        || data_writable_len % SECTOR_SIZE != 0
                        || data_writable_len > max_io_bytes
                        || sector
                            .checked_add((data_writable_len / SECTOR_SIZE) as u64)
                            .map_or(true, |e| e > capacity_sectors)
                    {
                        stats.errors += 1;
                        (VIRTIO_BLK_S_IOERR, 1)
                    } else {
                        scratch.resize(data_writable_len, 0);
                        if backend
                            .read_sectors(sector, &mut scratch[..data_writable_len])
                            .is_ok()
                        {
                            chain.write_at(mem, 0, &scratch[..data_writable_len])?;
                            stats.reads += 1;
                            let used_len = u32::try_from(data_writable_len + 1).unwrap_or(u32::MAX);
                            (VIRTIO_BLK_S_OK, used_len)
                        } else {
                            stats.errors += 1;
                            (VIRTIO_BLK_S_IOERR, 1)
                        }
                    }
                }
                VIRTIO_BLK_T_OUT => {
                    // Zero-copy fast path: `[hdr_seg(16), data_seg]`
                    if chain.readable.len() == 2 && chain.readable[0].len == 16 {
                        let data_seg = chain.readable[1];
                        let data_len = data_seg.len as usize;
                        if data_len == 0 || data_len > max_io_bytes {
                            stats.errors += 1;
                            (VIRTIO_BLK_S_IOERR, 1)
                        } else {
                            let src = mem.slice(data_seg.gpa, data_len)?;
                            if backend.write_sectors(sector, src).is_ok() {
                                stats.writes += 1;
                                (VIRTIO_BLK_S_OK, 1)
                            } else {
                                stats.errors += 1;
                                (VIRTIO_BLK_S_IOERR, 1)
                            }
                        }
                    } else {
                        let readable_total = chain.total_readable_bytes();
                        let payload_len = readable_total.saturating_sub(16);
                        if readable_total < 16
                            || payload_len == 0
                            || payload_len % SECTOR_SIZE != 0
                            || payload_len > max_io_bytes
                            || sector
                                .checked_add((payload_len / SECTOR_SIZE) as u64)
                                .map_or(true, |e| e > capacity_sectors)
                        {
                            stats.errors += 1;
                            (VIRTIO_BLK_S_IOERR, 1)
                        } else {
                            chain.read_all_into(mem, scratch)?;
                            let payload = &scratch[16..];
                            if backend.write_sectors(sector, payload).is_ok() {
                                stats.writes += 1;
                                (VIRTIO_BLK_S_OK, 1)
                            } else {
                                stats.errors += 1;
                                (VIRTIO_BLK_S_IOERR, 1)
                            }
                        }
                    }
                }
                VIRTIO_BLK_T_FLUSH => {
                    if backend.flush().is_ok() {
                        stats.flushes += 1;
                        (VIRTIO_BLK_S_OK, 1)
                    } else {
                        stats.errors += 1;
                        (VIRTIO_BLK_S_IOERR, 1)
                    }
                }
                VIRTIO_BLK_T_GET_ID => {
                    let id = *backend.device_id();
                    let n = id.len().min(data_writable_len);
                    chain.write_at(mem, 0, &id[..n])?;
                    stats.get_ids += 1;
                    (VIRTIO_BLK_S_OK, (n + 1) as u32)
                }
                _ => {
                    stats.errors += 1;
                    (VIRTIO_BLK_S_UNSUPP, 1)
                }
            };

            chain.write_at(mem, data_writable_len, &[status])?;
            vq.push_used(mem, chain.head_idx, bytes_written)?;
        }
        Ok(processed)
    }

    /// Drains and executes all pending VirtIO-Blk requests in `vq`, pushing completions to the Used Ring.
    /// Returns the number of requests processed.
    #[inline]
    pub fn process_queue(
        &mut self,
        vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
    ) -> Result<usize, VirtqueueError> {
        self.process_available_batch(vq, mem, usize::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtqueue::{VringDesc, VRING_DESC_F_NEXT, VRING_DESC_F_WRITE, VRING_DESC_SIZE};
    use taichu_arch::GuestPhysAddr;

    #[test]
    fn virtio_blk_write_read_flush_get_id_end_to_end() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x2_0000)
            .unwrap();

        let desc_gpa = GuestPhysAddr::new(0x5000_0000);
        let avail_gpa = GuestPhysAddr::new(0x5000_1000);
        let used_gpa = GuestPhysAddr::new(0x5000_2000);
        let mut vq = SplitVirtqueue::new(&mem, 16, desc_gpa, avail_gpa, used_gpa).unwrap();

        let backend = MemoryBlockBackend::new(64, false, "TAICHU-BLK0");
        let mut blk = VirtioBlkDevice::new(backend);
        assert_eq!(blk.config.capacity_sectors, 64);

        let hdr_gpa = GuestPhysAddr::new(0x5000_4000);
        let data_gpa = GuestPhysAddr::new(0x5000_5000);
        let status_gpa = GuestPhysAddr::new(0x5000_6000);
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        hdr[8..16].copy_from_slice(&3u64.to_le_bytes());
        mem.write_bytes(hdr_gpa, &hdr).unwrap();
        let pattern = vec![0xA5u8; SECTOR_SIZE];
        mem.write_bytes(data_gpa, &pattern).unwrap();

        VringDesc {
            addr: hdr_gpa,
            len: 16,
            flags: VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        VringDesc {
            addr: data_gpa,
            len: SECTOR_SIZE as u32,
            flags: VRING_DESC_F_NEXT,
            next: 2,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + VRING_DESC_SIZE),
        )
        .unwrap();
        VringDesc {
            addr: status_gpa,
            len: 1,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + 2 * VRING_DESC_SIZE),
        )
        .unwrap();

        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 1)
            .unwrap();
        assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
        let mut st = [0u8; 1];
        mem.read_bytes(status_gpa, &mut st).unwrap();
        assert_eq!(st[0], VIRTIO_BLK_S_OK);

        let read_gpa = GuestPhysAddr::new(0x5000_7000);
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        mem.write_bytes(hdr_gpa, &hdr).unwrap();
        VringDesc {
            addr: hdr_gpa,
            len: 16,
            flags: VRING_DESC_F_NEXT,
            next: 4,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + 3 * VRING_DESC_SIZE),
        )
        .unwrap();
        VringDesc {
            addr: read_gpa,
            len: SECTOR_SIZE as u32,
            flags: VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
            next: 5,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + 4 * VRING_DESC_SIZE),
        )
        .unwrap();
        VringDesc {
            addr: status_gpa,
            len: 1,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + 5 * VRING_DESC_SIZE),
        )
        .unwrap();

        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 6), 3)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 2)
            .unwrap();
        assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
        let mut read_back = vec![0u8; SECTOR_SIZE];
        mem.read_bytes(read_gpa, &mut read_back).unwrap();
        assert_eq!(read_back, pattern);
        assert_eq!(blk.stats.reads, 1);
        assert_eq!(blk.stats.writes, 1);
    }

    #[test]
    fn virtio_blk_rejects_sector_overflow_zero_len_and_readonly() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x2_0000)
            .unwrap();
        let desc_gpa = GuestPhysAddr::new(0x5000_0000);
        let avail_gpa = GuestPhysAddr::new(0x5000_1000);
        let used_gpa = GuestPhysAddr::new(0x5000_2000);
        let mut vq = SplitVirtqueue::new(&mem, 16, desc_gpa, avail_gpa, used_gpa).unwrap();

        let mut blk = VirtioBlkDevice::new(MemoryBlockBackend::new(8, true, "RO-DISK"));
        let hdr_gpa = GuestPhysAddr::new(0x5000_4000);
        let data_gpa = GuestPhysAddr::new(0x5000_5000);
        let status_gpa = GuestPhysAddr::new(0x5000_6000);

        // 1. Sector u64::MAX overflow on READ must return IOERR safely.
        let mut hdr = [0u8; 16];
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        hdr[8..16].copy_from_slice(&u64::MAX.to_le_bytes());
        mem.write_bytes(hdr_gpa, &hdr).unwrap();
        VringDesc {
            addr: hdr_gpa,
            len: 16,
            flags: VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        VringDesc {
            addr: data_gpa,
            len: SECTOR_SIZE as u32,
            flags: VRING_DESC_F_NEXT | VRING_DESC_F_WRITE,
            next: 2,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + VRING_DESC_SIZE),
        )
        .unwrap();
        VringDesc {
            addr: status_gpa,
            len: 1,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + 2 * VRING_DESC_SIZE),
        )
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 1)
            .unwrap();
        assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
        assert_eq!(mem.slice(status_gpa, 1).unwrap()[0], VIRTIO_BLK_S_IOERR);

        // 2. Write to read-only backend must return IOERR.
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_OUT.to_le_bytes());
        hdr[8..16].copy_from_slice(&0u64.to_le_bytes());
        mem.write_bytes(hdr_gpa, &hdr).unwrap();
        VringDesc {
            addr: data_gpa,
            len: SECTOR_SIZE as u32,
            flags: VRING_DESC_F_NEXT,
            next: 2,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(desc_gpa.as_u64() + VRING_DESC_SIZE),
        )
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 6), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 2)
            .unwrap();
        assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
        assert_eq!(mem.slice(status_gpa, 1).unwrap()[0], VIRTIO_BLK_S_IOERR);

        // 3. Zero-byte data read (status-only writable descriptor) must return IOERR.
        hdr[0..4].copy_from_slice(&VIRTIO_BLK_T_IN.to_le_bytes());
        mem.write_bytes(hdr_gpa, &hdr).unwrap();
        VringDesc {
            addr: hdr_gpa,
            len: 16,
            flags: VRING_DESC_F_NEXT,
            next: 2,
        }
        .write_to(&mut mem, desc_gpa)
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 8), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(avail_gpa.as_u64() + 2), 3)
            .unwrap();
        assert_eq!(blk.process_queue(&mut vq, &mut mem).unwrap(), 1);
        assert_eq!(mem.slice(status_gpa, 1).unwrap()[0], VIRTIO_BLK_S_IOERR);
        assert_eq!(blk.stats.errors, 3);
    }
}
