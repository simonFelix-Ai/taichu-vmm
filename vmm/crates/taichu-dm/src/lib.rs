// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

//! `taichu-dm`: Commercial Rust Dom0 VirtIO Device Model for Taichu.
//!
//! Provides bounds-checked split-virtqueue descriptor processing ([`virtqueue`]) and safe
//! VirtIO-Blk ([`vblk`]), VirtIO-Net ([`vnet`]), and VirtIO-Console ([`vconsole`]) backends.

pub mod vblk;
pub mod vconsole;
pub mod virtqueue;
pub mod vnet;

pub use vblk::{
    BlkStats, BlockBackend, BlockError, FileBlockBackend, MemoryBlockBackend, VirtioBlkConfig,
    VirtioBlkDevice, SECTOR_SIZE, VIRTIO_BLK_S_IOERR, VIRTIO_BLK_S_OK, VIRTIO_BLK_S_UNSUPP,
    VIRTIO_BLK_T_FLUSH, VIRTIO_BLK_T_GET_ID, VIRTIO_BLK_T_IN, VIRTIO_BLK_T_OUT,
};
pub use vconsole::VirtioConsoleDevice;
pub use virtqueue::{
    DescriptorChain, DescriptorSegment, GuestMemoryMap, GuestMemoryRegion, SegmentVec,
    SplitVirtqueue, VirtqueueError, VringDesc, VRING_AVAIL_F_NO_INTERRUPT, VRING_DESC_F_INDIRECT,
    VRING_DESC_F_NEXT, VRING_DESC_F_WRITE, VRING_DESC_SIZE, VRING_USED_F_NO_NOTIFY,
};
pub use vnet::{
    NetBackend, NetError, NetStats, RingNetBackend, VirtioNetDevice, VirtioNetHdr,
    MAX_ETH_FRAME_LEN, VIRTIO_NET_HDR_LEN,
};
