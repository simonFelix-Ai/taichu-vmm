// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use taichu_config::boot::KernelProfile;

// Shared by build.rs and EL2 so the embedded blob cannot grant itself a device.
pub const PROFILE: KernelProfile = if cfg!(feature = "rk3588-workloads") {
    KernelProfile::Rk3588Workloads
} else if cfg!(feature = "rk3588-qual") {
    KernelProfile::Rk3588Qualification
} else if cfg!(feature = "dual-os") {
    KernelProfile::DualOs
} else if cfg!(feature = "rk3588") {
    KernelProfile::Rk3588Smoke
} else {
    KernelProfile::QemuSmoke
};
