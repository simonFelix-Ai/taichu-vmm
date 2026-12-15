// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! VirtIO-Console backend with bounded TX/RX stream buffers over [`SplitVirtqueue`].
//!
//! Uses zero-copy guest slices and a reusable `DescriptorChain` + scratch buffer to avoid
//! per-descriptor heap allocations.

use std::collections::VecDeque;

use crate::virtqueue::{DescriptorChain, GuestMemoryMap, SplitVirtqueue, VirtqueueError};

/// VirtIO-Console device managing TX (guest -> host) and RX (host -> guest) stream buffers.
#[derive(Debug, Clone)]
pub struct VirtioConsoleDevice {
    pub tx_buf: VecDeque<u8>,
    pub rx_buf: VecDeque<u8>,
    pub max_buffer_bytes: usize,
    scratch: Vec<u8>,
    reusable_chain: DescriptorChain,
}

impl Default for VirtioConsoleDevice {
    fn default() -> Self {
        Self::new(65536)
    }
}

impl VirtioConsoleDevice {
    pub fn new(max_buffer_bytes: usize) -> Self {
        Self {
            tx_buf: VecDeque::new(),
            rx_buf: VecDeque::new(),
            max_buffer_bytes: max_buffer_bytes.max(64),
            scratch: Vec::with_capacity(512),
            reusable_chain: DescriptorChain::new(),
        }
    }

    #[inline]
    fn push_bounded(buf: &mut VecDeque<u8>, max_bytes: usize, data: &[u8]) {
        if data.len() >= max_bytes {
            buf.clear();
            buf.extend(&data[data.len() - max_bytes..]);
        } else {
            let excess = (buf.len() + data.len()).saturating_sub(max_bytes);
            if excess > 0 {
                buf.drain(..excess);
            }
            buf.extend(data);
        }
    }

    /// Queues host-to-guest input bytes for delivery on the next [`Self::process_rx`] pass.
    pub fn push_rx_bytes(&mut self, data: &[u8]) {
        Self::push_bounded(&mut self.rx_buf, self.max_buffer_bytes, data);
    }

    /// Drains all guest-written output bytes captured by [`Self::process_tx`].
    pub fn drain_tx(&mut self) -> Vec<u8> {
        self.tx_buf.drain(..).collect()
    }

    /// Drains TX bytes as a lossy UTF-8 string.
    pub fn drain_tx_string(&mut self) -> String {
        String::from_utf8_lossy(&self.drain_tx()).into_owned()
    }

    /// Consumes up to `max_requests` guest TX buffers from `tx_vq` into `tx_buf`.
    pub fn process_tx_batch(
        &mut self,
        tx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
        max_requests: usize,
    ) -> Result<usize, VirtqueueError> {
        let Self {
            tx_buf,
            max_buffer_bytes,
            reusable_chain: chain,
            ..
        } = self;
        let max_bytes = *max_buffer_bytes;
        let mut count = 0usize;
        while count < max_requests && tx_vq.pop_avail_into(mem, chain)? {
            for seg in chain.readable.iter() {
                let bytes = mem.slice(seg.gpa, seg.len as usize)?;
                Self::push_bounded(tx_buf, max_bytes, bytes);
            }
            tx_vq.push_used(mem, chain.head_idx, 0)?;
            count += 1;
        }
        Ok(count)
    }

    /// Consumes guest TX buffers from `tx_vq` into `tx_buf`.
    pub fn process_tx(
        &mut self,
        tx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
    ) -> Result<usize, VirtqueueError> {
        self.process_tx_batch(tx_vq, mem, usize::MAX)
    }

    /// Delivers queued `rx_buf` bytes into up to `max_requests` available guest RX buffers.
    pub fn process_rx_batch(
        &mut self,
        rx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
        max_requests: usize,
    ) -> Result<usize, VirtqueueError> {
        let Self {
            rx_buf,
            scratch,
            reusable_chain: chain,
            ..
        } = self;
        let mut count = 0usize;
        while count < max_requests && !rx_buf.is_empty() {
            if !rx_vq.pop_avail_into(mem, chain)? {
                break;
            }
            let cap = chain.total_writable_bytes().min(u32::MAX as usize);
            let to_send = cap.min(rx_buf.len());
            scratch.clear();
            scratch.extend(rx_buf.drain(..to_send));
            let written = chain.write_at(mem, 0, scratch)?;
            rx_vq.push_used(mem, chain.head_idx, written as u32)?;
            count += 1;
        }
        Ok(count)
    }

    /// Delivers queued `rx_buf` bytes into available guest RX buffers on `rx_vq`.
    pub fn process_rx(
        &mut self,
        rx_vq: &mut SplitVirtqueue,
        mem: &mut GuestMemoryMap,
    ) -> Result<usize, VirtqueueError> {
        self.process_rx_batch(rx_vq, mem, usize::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::virtqueue::{VringDesc, VRING_DESC_F_WRITE};
    use taichu_arch::GuestPhysAddr;

    #[test]
    fn virtio_console_tx_rx_streams() {
        let mut mem = GuestMemoryMap::new();
        mem.add_region(GuestPhysAddr::new(0x5000_0000), 0x1_0000)
            .unwrap();

        let mut tx_vq = SplitVirtqueue::new(
            &mem,
            8,
            GuestPhysAddr::new(0x5000_0000),
            GuestPhysAddr::new(0x5000_1000),
            GuestPhysAddr::new(0x5000_2000),
        )
        .unwrap();
        let mut rx_vq = SplitVirtqueue::new(
            &mem,
            8,
            GuestPhysAddr::new(0x5000_3000),
            GuestPhysAddr::new(0x5000_4000),
            GuestPhysAddr::new(0x5000_5000),
        )
        .unwrap();

        let mut con = VirtioConsoleDevice::default();
        mem.write_bytes(GuestPhysAddr::new(0x5000_6000), b"taichu-dm\n")
            .unwrap();
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_6000),
            len: 10,
            flags: 0,
            next: 0,
        }
        .write_to(&mut mem, GuestPhysAddr::new(0x5000_0000))
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(0x5000_1004), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(0x5000_1002), 1)
            .unwrap();

        assert_eq!(con.process_tx(&mut tx_vq, &mut mem).unwrap(), 1);
        assert_eq!(con.drain_tx_string(), "taichu-dm\n");

        con.push_rx_bytes(b"ACK");
        VringDesc {
            addr: GuestPhysAddr::new(0x5000_7000),
            len: 16,
            flags: VRING_DESC_F_WRITE,
            next: 0,
        }
        .write_to(&mut mem, GuestPhysAddr::new(0x5000_3000))
        .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(0x5000_4004), 0)
            .unwrap();
        mem.write_u16_le(GuestPhysAddr::new(0x5000_4002), 1)
            .unwrap();

        assert_eq!(con.process_rx(&mut rx_vq, &mut mem).unwrap(), 1);
        let mut buf = [0u8; 3];
        mem.read_bytes(GuestPhysAddr::new(0x5000_7000), &mut buf)
            .unwrap();
        assert_eq!(&buf, b"ACK");
    }
}
