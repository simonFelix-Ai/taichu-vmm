// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! VirtIO-Net backend (`virtio_net_hdr` framing, TX/RX ring buffers, loopback & TAP-ready trait).
//!
//! Eliminates per-packet heap allocations via zero-copy single-segment guest slices,
//! reusable scatter-gather scratch buffers, and pooled frame buffers in [`RingNetBackend`].

use std::collections::VecDeque;
use std::fmt;

use crate::virtqueue::{DescriptorChain, GuestMemoryMap, SplitVirtqueue, VirtqueueError};

/// Size of `virtio_net_hdr_v1` in bytes (12 bytes for `VIRTIO_F_VERSION_1`).
pub const VIRTIO_NET_HDR_LEN: usize = 12;

/// Maximum Ethernet frame size supported (jumbo-safe bound).
pub const MAX_ETH_FRAME_LEN: usize = 9216;

/// VirtIO-Net v1 packet header (`struct virtio_net_hdr_v1`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VirtioNetHdr {
    pub flags: u8,
    pub gso_type: u8,
    pub hdr_len: u16,
    pub gso_size: u16,
    pub csum_start: u16,
    pub csum_offset: u16,
    pub num_buffers: u16,
}

impl VirtioNetHdr {
    #[inline(always)]
    pub fn to_bytes(&self) -> [u8; VIRTIO_NET_HDR_LEN] {
        let mut buf = [0u8; VIRTIO_NET_HDR_LEN];
        buf[0] = self.flags;
        buf[1] = self.gso_type;
        buf[2..4].copy_from_slice(&self.hdr_len.to_le_bytes());
        buf[4..6].copy_from_slice(&self.gso_size.to_le_bytes());
        buf[6..8].copy_from_slice(&self.csum_start.to_le_bytes());
        buf[8..10].copy_from_slice(&self.csum_offset.to_le_bytes());
        buf[10..12].copy_from_slice(&self.num_buffers.to_le_bytes());
        buf
    }

    pub fn from_bytes(raw: &[u8]) -> Option<Self> {
        if raw.len() < VIRTIO_NET_HDR_LEN {
            return None;
        }
        Some(Self {
            flags: raw[0],
            gso_type: raw[1],
            hdr_len: u16::from_le_bytes(raw[2..4].try_into().unwrap()),
            gso_size: u16::from_le_bytes(raw[4..6].try_into().unwrap()),
            csum_start: u16::from_le_bytes(raw[6..8].try_into().unwrap()),
            csum_offset: u16::from_le_bytes(raw[8..10].try_into().unwrap()),
            num_buffers: u16::from_le_bytes(raw[10..12].try_into().unwrap()),
        })
    }
}

/// Errors produced by [`NetBackend`] implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetError {
    FrameTooLarge(usize),
    QueueFull,
    Io(String),
}

impl fmt::Display for NetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooLarge(len) => write!(f, "Ethernet frame too large: {} bytes", len),
            Self::QueueFull => write!(f, "network backend TX queue full"),
            Self::Io(msg) => write!(f, "network I/O error: {}", msg),
        }
    }
}

impl std::error::Error for NetError {}

/// TAP-ready network backend trait for [`VirtioNetDevice`].
pub trait NetBackend {
    fn mac_addr(&self) -> [u8; 6];
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), NetError>;
    fn recv_frame(&mut self) -> Option<Vec<u8>>;

    /// Zero-allocation RX copy into caller-provided `dst` buffer (optional override).
    fn recv_frame_into(&mut self, dst: &mut Vec<u8>) -> bool {
        if let Some(frame) = self.recv_frame() {
            dst.clear();
            dst.extend_from_slice(&frame);
            true
        } else {
            false
        }
    }

    /// Peeks the next queued RX frame in place without popping it (optional zero-copy override).
    fn peek_rx_frame(&self) -> Option<&[u8]> {
        None
    }

    /// Consumes and recycles the front RX frame previously inspected via [`Self::peek_rx_frame`].
    fn consume_rx_frame(&mut self) {
        let _ = self.recv_frame();
    }
}

/// Ring-buffered network backend supporting optional loopback mode and buffer pooling.
#[derive(Debug, Clone)]
pub struct RingNetBackend {
    pub mac: [u8; 6],
    pub loopback: bool,
    pub capacity: usize,
    pub tx_frames: VecDeque<Vec<u8>>,
    pub rx_frames: VecDeque<Vec<u8>>,
    free_pool: Vec<Vec<u8>>,
}

impl RingNetBackend {
    pub fn new(mac: [u8; 6], loopback: bool, capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            mac,
            loopback,
            capacity: cap,
            tx_frames: VecDeque::with_capacity(cap),
            rx_frames: VecDeque::with_capacity(cap),
            free_pool: Vec::with_capacity(cap),
        }
    }

    #[inline(always)]
    fn alloc_frame_buf(&mut self, frame: &[u8]) -> Vec<u8> {
        let mut buf = self
            .free_pool
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(2048));
        buf.clear();
        buf.extend_from_slice(frame);
        buf
    }

    #[inline(always)]
    fn recycle_buf(&mut self, mut buf: Vec<u8>) {
        if self.free_pool.len() < self.capacity {
            buf.clear();
            self.free_pool.push(buf);
        }
    }

    /// Pushes an externally received Ethernet frame into the RX queue for guest delivery.
    pub fn push_rx_frame(&mut self, frame: Vec<u8>) -> Result<(), NetError> {
        if frame.len() > MAX_ETH_FRAME_LEN {
            return Err(NetError::FrameTooLarge(frame.len()));
        }
        if self.rx_frames.len() >= self.capacity {
            return Err(NetError::QueueFull);
        }
        self.rx_frames.push_back(frame);
        Ok(())
    }

    /// Pops one frame transmitted by the guest (when `loopback == false`).
    pub fn pop_tx_frame(&mut self) -> Option<Vec<u8>> {
        self.tx_frames.pop_front()
    }
}

impl NetBackend for RingNetBackend {
    fn mac_addr(&self) -> [u8; 6] {
        self.mac
    }

    #[inline]
    fn send_frame(&mut self, frame: &[u8]) -> Result<(), NetError> {
        if frame.len() > MAX_ETH_FRAME_LEN {
            return Err(NetError::FrameTooLarge(frame.len()));
        }
        if self.loopback {
            if self.rx_frames.len() >= self.capacity {
                return Err(NetError::QueueFull);
            }
            let buf = self.alloc_frame_buf(frame);
            self.rx_frames.push_back(buf);
        } else {
            if self.tx_frames.len() >= self.capacity {
                return Err(NetError::QueueFull);
            }
            let buf = self.alloc_frame_buf(frame);
            self.tx_frames.push_back(buf);
        }
        Ok(())
    }

    #[inline]
    fn recv_frame(&mut self) -> Option<Vec<u8>> {
        self.rx_frames.pop_front()
    }

    #[inline]
    fn recv_frame_into(&mut self, dst: &mut Vec<u8>) -> bool {
        let Some(buf) = self.rx_frames.pop_front() else {
            return false;
        };
        dst.clear();
        dst.extend_from_slice(&buf);
        self.recycle_buf(buf);
        true
    }

    #[inline(always)]
    fn peek_rx_frame(&self) -> Option<&[u8]> {
        self.rx_frames.front().map(Vec::as_slice)
    }

    #[inline(always)]
    fn consume_rx_frame(&mut self) {
        if let Some(buf) = self.rx_frames.pop_front() {
            self.recycle_buf(buf);
        }
    }
}

/// Statistics tracked by [`VirtioNetDevice`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct NetStats {
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub dropped: u64,
}

/// VirtIO-Net device processor over TX and RX [`SplitVirtqueue`]s.
pub struct VirtioNetDevice<B: NetBackend> {
    pub backend: B,
    pub stats: NetStats,
    scratch: Vec<u8>,
    frame_scratch: Vec<u8>,
    reusable_chain: DescriptorChain,
}

impl<B: NetBackend> VirtioNetDevice<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            stats: NetStats::default(),
            scratch: Vec::with_capacity(2048),
            frame_scratch: Vec::with_capacity(2048),
            reusable_chain: DescriptorChain::new(),
        }
    }

    /// Processes up to `max_packets` guest-transmitted packets from `tx_vq` with zero heap
    /// allocations on standard single-segment packets.
    #[inline]
    pub fn process_tx_batch(
        &mut self,
        tx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
        max_packets: usize,
    ) -> Result<usize, VirtqueueError> {
        let Self {
            backend,
            stats,
            scratch,
            reusable_chain: chain,
            ..
        } = self;
        let mut count = 0usize;

        while count < max_packets && tx_vq.pop_avail_into(mem, chain)? {
            count += 1;
            if chain.readable.len() == 1 {
                let seg = chain.readable[0];
                let raw = mem.slice(seg.gpa, seg.len as usize)?;
                if raw.len() >= VIRTIO_NET_HDR_LEN {
                    let frame = &raw[VIRTIO_NET_HDR_LEN..];
                    if backend.send_frame(frame).is_ok() {
                        stats.tx_packets += 1;
                        stats.tx_bytes += frame.len() as u64;
                    } else {
                        stats.dropped += 1;
                    }
                } else {
                    stats.dropped += 1;
                }
            } else {
                let total = chain.total_readable_bytes();
                if total < VIRTIO_NET_HDR_LEN || total - VIRTIO_NET_HDR_LEN > MAX_ETH_FRAME_LEN {
                    stats.dropped += 1;
                } else {
                    chain.read_all_into(mem, scratch)?;
                    let frame = &scratch[VIRTIO_NET_HDR_LEN..];
                    if backend.send_frame(frame).is_ok() {
                        stats.tx_packets += 1;
                        stats.tx_bytes += frame.len() as u64;
                    } else {
                        stats.dropped += 1;
                    }
                }
            }
            tx_vq.push_used(mem, chain.head_idx, 0)?;
        }
        Ok(count)
    }

    /// Processes guest-transmitted packets from `tx_vq`, stripping `VirtioNetHdr` and
    /// forwarding raw Ethernet frames to `backend`.
    #[inline]
    pub fn process_tx(
        &mut self,
        tx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
    ) -> Result<usize, VirtqueueError> {
        self.process_tx_batch(tx_vq, mem, usize::MAX)
    }

    /// Processes up to `max_packets` queued RX frames, including drops. Returns the number
    /// delivered to guest buffers with a `VirtioNetHdr` (`num_buffers = 1`). Uses direct
    /// single-copy guest memory writes when supported by `backend`.
    #[inline]
    pub fn process_rx_batch(
        &mut self,
        rx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
        max_packets: usize,
    ) -> Result<usize, VirtqueueError> {
        let Self {
            backend,
            stats,
            scratch,
            frame_scratch,
            reusable_chain: chain,
        } = self;
        let mut count = 0usize;
        let hdr_bytes = VirtioNetHdr {
            num_buffers: 1,
            ..Default::default()
        }
        .to_bytes();

        for _ in 0..max_packets {
            if let Some(frame) = backend.peek_rx_frame() {
                let frame_len = frame.len();
                let Some(total_needed) = frame_len.checked_add(VIRTIO_NET_HDR_LEN) else {
                    backend.consume_rx_frame();
                    stats.dropped += 1;
                    continue;
                };
                if frame_len > MAX_ETH_FRAME_LEN {
                    backend.consume_rx_frame();
                    stats.dropped += 1;
                    continue;
                }
                // Pop descriptor BEFORE consuming RX frame so errors or empty ring never drop frames.
                if !rx_vq.pop_avail_into(mem, chain)? {
                    break;
                }
                if chain.writable.len() == 1 && (chain.writable[0].len as usize) >= total_needed {
                    let seg = chain.writable[0];
                    let dst = mem.slice_mut(seg.gpa, total_needed)?;
                    dst[..VIRTIO_NET_HDR_LEN].copy_from_slice(&hdr_bytes);
                    dst[VIRTIO_NET_HDR_LEN..total_needed].copy_from_slice(frame);
                    rx_vq.push_used(mem, chain.head_idx, total_needed as u32)?;
                    stats.rx_packets += 1;
                    stats.rx_bytes += frame_len as u64;
                    count += 1;
                } else if chain.total_writable_bytes() >= total_needed {
                    scratch.clear();
                    scratch.reserve(total_needed);
                    scratch.extend_from_slice(&hdr_bytes);
                    scratch.extend_from_slice(frame);
                    let written = chain.write_at(mem, 0, scratch)?;
                    rx_vq.push_used(mem, chain.head_idx, written as u32)?;
                    stats.rx_packets += 1;
                    stats.rx_bytes += frame_len as u64;
                    count += 1;
                } else {
                    stats.dropped += 1;
                    rx_vq.push_used(mem, chain.head_idx, 0)?;
                }
                backend.consume_rx_frame();
            } else {
                // Fallback path for custom NetBackends that do not implement `peek_rx_frame`.
                if rx_vq.pending_avail(mem)? == 0 {
                    break;
                }
                if !backend.recv_frame_into(frame_scratch) {
                    break;
                }
                let frame_len = frame_scratch.len();
                let Some(total_needed) = frame_len.checked_add(VIRTIO_NET_HDR_LEN) else {
                    stats.dropped += 1;
                    continue;
                };
                if frame_len > MAX_ETH_FRAME_LEN {
                    stats.dropped += 1;
                    continue;
                }
                if !rx_vq.pop_avail_into(mem, chain)? {
                    stats.dropped += 1;
                    break;
                }
                if chain.writable.len() == 1 && (chain.writable[0].len as usize) >= total_needed {
                    let seg = chain.writable[0];
                    let dst = mem.slice_mut(seg.gpa, total_needed)?;
                    dst[..VIRTIO_NET_HDR_LEN].copy_from_slice(&hdr_bytes);
                    dst[VIRTIO_NET_HDR_LEN..total_needed].copy_from_slice(frame_scratch);
                    rx_vq.push_used(mem, chain.head_idx, total_needed as u32)?;
                    stats.rx_packets += 1;
                    stats.rx_bytes += frame_len as u64;
                    count += 1;
                } else if chain.total_writable_bytes() >= total_needed {
                    scratch.clear();
                    scratch.reserve(total_needed);
                    scratch.extend_from_slice(&hdr_bytes);
                    scratch.extend_from_slice(frame_scratch);
                    let written = chain.write_at(mem, 0, scratch)?;
                    rx_vq.push_used(mem, chain.head_idx, written as u32)?;
                    stats.rx_packets += 1;
                    stats.rx_bytes += frame_len as u64;
                    count += 1;
                } else {
                    stats.dropped += 1;
                    rx_vq.push_used(mem, chain.head_idx, 0)?;
                }
            }
        }
        Ok(count)
    }

    /// Delivers queued RX Ethernet frames from `backend` into guest buffers in `rx_vq`,
    /// prepending a `VirtioNetHdr` (`num_buffers = 1`).
    #[inline]
    pub fn process_rx(
        &mut self,
        rx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
    ) -> Result<usize, VirtqueueError> {
        self.process_rx_batch(rx_vq, mem, usize::MAX)
    }

    /// Applies `max_packets` separately to TX and RX. Returns TX chains consumed
    /// and RX frames delivered. Drops use the budget and can advance the RX
    /// used ring even when the returned RX count is zero.
    #[inline]
    pub fn process_available_batch(
        &mut self,
        tx_vq: &mut SplitVirtqueue,
        rx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
        max_packets: usize,
    ) -> Result<(usize, usize), VirtqueueError> {
        let tx = self.process_tx_batch(tx_vq, mem, max_packets)?;
        let rx = self.process_rx_batch(rx_vq, mem, max_packets)?;
        Ok((tx, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtqueue::{VringDesc, VRING_DESC_F_WRITE};
    use taichu_arch::GuestPhysAddr;

    struct NoPeek(RingNetBackend);

    impl NetBackend for NoPeek {
        fn mac_addr(&self) -> [u8; 6] {
            self.0.mac_addr()
        }

        fn send_frame(&mut self, frame: &[u8]) -> Result<(), NetError> {
            self.0.send_frame(frame)
        }

        fn recv_frame(&mut self) -> Option<Vec<u8>> {
            self.0.recv_frame()
        }
    }

    fn check_rx_budget(backend: impl NetBackend) {
        let mut mem = GuestMemoryMap::new();
        let gpa = GuestPhysAddr::new;
        mem.add_region(gpa(0x1000), 0x5000).unwrap();
        let mut rx = SplitVirtqueue::new(&mem, 8, gpa(0x1000), gpa(0x2000), gpa(0x3000)).unwrap();
        // First buffer is too small for its frame, the second one fits.
        for i in 0..2 {
            VringDesc {
                addr: gpa(0x4000 + 0x1000 * i),
                len: 1024,
                flags: VRING_DESC_F_WRITE,
                next: 0,
            }
            .write_to(&mut mem, gpa(0x1000 + 16 * i))
            .unwrap();
            mem.write_u16_le(gpa(0x2004 + 2 * i), i as u16).unwrap();
        }
        mem.write_u16_le(gpa(0x2002), 2).unwrap();
        let mut net = VirtioNetDevice::new(backend);
        assert_eq!(net.process_rx_batch(&mut rx, &mut mem, 0), Ok(0));
        assert_eq!(rx.pending_avail(&mem), Ok(2));
        assert_eq!(net.process_rx_batch(&mut rx, &mut mem, 1), Ok(0));
        assert_eq!(rx.pending_avail(&mem), Ok(1));
        assert_eq!(net.stats.dropped, 1);
        assert_eq!(net.process_rx_batch(&mut rx, &mut mem, 1), Ok(1));
        assert_eq!(rx.pending_avail(&mem), Ok(0));
        assert_eq!(net.stats.rx_bytes, 64);
        assert_eq!(net.stats.dropped, 1);
    }

    fn rx_frames() -> RingNetBackend {
        let mut backend = RingNetBackend::new([0; 6], false, 2);
        backend.push_rx_frame(vec![0; 1500]).unwrap();
        backend.push_rx_frame(vec![0; 64]).unwrap();
        backend
    }

    #[test]
    fn dropped_frames_consume_rx_budget_with_peek() {
        check_rx_budget(rx_frames());
    }

    #[test]
    fn dropped_frames_consume_rx_budget_without_peek() {
        check_rx_budget(NoPeek(rx_frames()));
    }

    #[test]
    fn virtio_net_loopback_tx_rx_end_to_end() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x2_0000)
            .unwrap();

        let tx_desc = GuestPhysAddr::new(0x5000_0000);
        let tx_avail = GuestPhysAddr::new(0x5000_1000);
        let tx_used = GuestPhysAddr::new(0x5000_2000);
        let mut tx_vq = SplitVirtqueue::new(&mem, 8, tx_desc, tx_avail, tx_used).unwrap();

        let rx_desc = GuestPhysAddr::new(0x5000_3000);
        let rx_avail = GuestPhysAddr::new(0x5000_4000);
        let rx_used = GuestPhysAddr::new(0x5000_5000);
        let mut rx_vq = SplitVirtqueue::new(&mem, 8, rx_desc, rx_avail, rx_used).unwrap();

        let backend = RingNetBackend::new([0x52, 0x54, 0xAA, 0xBB, 0xCC, 0xDD], true, 16);
        let mut net = VirtioNetDevice::new(backend);

        let tx_buf = GuestPhysAddr::new(0x5000_8000);
        let eth_frame = b"\xff\xff\xff\xff\xff\xff\x52\x54\xaa\xbb\xcc\xdd\x08\x00HELLO_NET";
        let mut pkt = Vec::from(VirtioNetHdr::default().to_bytes());
        pkt.extend_from_slice(eth_frame);
        mem.write_bytes(tx_buf, &pkt).unwrap();

        VringDesc {
            addr: tx_buf,
            len: pkt.len() as u32,
            flags: 0,
            next: 0,
        }
        .write_to(&mut mem, tx_desc)
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(tx_avail.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(tx_avail.as_u64() + 2), 1)
            .unwrap();

        let rx_buf = GuestPhysAddr::new(0x5000_9000);
        VringDesc {
            addr: rx_buf,
            len: 256,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(&mut mem, rx_desc)
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(rx_avail.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(rx_avail.as_u64() + 2), 1)
            .unwrap();

        assert_eq!(net.process_tx(&mut tx_vq, &mut mem).unwrap(), 1);
        assert_eq!(net.process_rx(&mut rx_vq, &mut mem).unwrap(), 1);

        let mut received = vec![0u8; pkt.len()];
        mem.read_bytes(rx_buf, &mut received).unwrap();
        let hdr = VirtioNetHdr::from_bytes(&received[..VIRTIO_NET_HDR_LEN]).unwrap();
        assert_eq!(hdr.num_buffers, 1);
        assert_eq!(&received[VIRTIO_NET_HDR_LEN..], eth_frame);
    }

    #[test]
    fn virtio_net_oversized_tx_and_rx_error_preserves_frame() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x4_0000)
            .unwrap();

        let tx_desc = GuestPhysAddr::new(0x5000_0000);
        let tx_avail = GuestPhysAddr::new(0x5000_1000);
        let tx_used = GuestPhysAddr::new(0x5000_2000);
        let mut tx_vq = SplitVirtqueue::new(&mem, 8, tx_desc, tx_avail, tx_used).unwrap();

        let rx_desc = GuestPhysAddr::new(0x5000_3000);
        let rx_avail = GuestPhysAddr::new(0x5000_4000);
        let rx_used = GuestPhysAddr::new(0x5000_5000);
        let mut rx_vq = SplitVirtqueue::new(&mem, 8, rx_desc, rx_avail, rx_used).unwrap();

        let mut backend = RingNetBackend::new([0x52, 0x54, 0, 0, 0, 2], false, 8);
        backend.push_rx_frame(b"KEEP_ME_SAFE".to_vec()).unwrap();
        let mut net = VirtioNetDevice::new(backend);

        // 1. Oversized 2-segment TX packet (> MAX_ETH_FRAME_LEN) dropped without OOM.
        VringDesc {
            addr: GuestPhysAddr::new(0x5001_0000),
            len: 6000,
            flags: crate::virtqueue::VRING_DESC_F_NEXT,
            next: 1,
        }
        .write_to(&mut mem, tx_desc)
        .unwrap();
        VringDesc {
            addr: GuestPhysAddr::new(0x5001_0000),
            len: 6000,
            flags: 0,
            next: 0,
        }
        .write_to(
            &mut mem,
            GuestPhysAddr::new(tx_desc.as_u64() + crate::virtqueue::VRING_DESC_SIZE),
        )
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(tx_avail.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(tx_avail.as_u64() + 2), 1)
            .unwrap();
        assert_eq!(net.process_tx(&mut tx_vq, &mut mem).unwrap(), 1);
        assert_eq!(net.stats.dropped, 1);

        // 2. Malformed RX descriptor (OOB GPA) must NOT lose the queued RX frame in RingNetBackend!
        VringDesc {
            addr: GuestPhysAddr::new(0xDEAD_0000),
            len: 128,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(&mut mem, rx_desc)
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(rx_avail.as_u64() + 4), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(rx_avail.as_u64() + 2), 1)
            .unwrap();
        assert!(net.process_rx(&mut rx_vq, &mut mem).is_err());
        // Frame is still safely buffered in backend!
        assert_eq!(net.backend.rx_frames.len(), 1);
    }
}
