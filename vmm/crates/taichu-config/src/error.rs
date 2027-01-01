// SPDX-License-Identifier: GPL-2.0-only OR LicenseRef-Hyper1-Commercial
// Copyright (c) 2026 Hyper-1 Project Contributors

use core::fmt;

/// Errors returned by `taichu-config` parsing, encoding, and export operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    /// Unknown board preset identifier.
    UnknownPreset(alloc::string::String),
    /// Unknown industry scenario identifier.
    UnknownScenario(alloc::string::String),
    /// Requested VM was not found in the system configuration.
    VmNotFound(alloc::string::String),
    /// Binary `.h1cfg` magic header mismatch.
    InvalidMagic,
    /// Binary `.h1cfg` format version is unsupported.
    UnsupportedVersion(u16),
    /// Binary `.h1cfg` buffer is truncated or length header mismatches actual payload.
    TruncatedBlob,
    /// Binary `.h1cfg` CRC32 verification failed.
    CrcMismatch { expected: u32, actual: u32 },
    /// Not enough memory to decode the payload or construct a diagnostic.
    AllocationFailed,
    /// Payload binary serialization or deserialization failed.
    Serialization(alloc::string::String),
    /// External `dtc` invocation or I/O failed (only under `std`).
    DtcFailed(alloc::string::String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigError::UnknownPreset(id) => write!(f, "unknown board preset: {id}"),
            ConfigError::UnknownScenario(id) => write!(f, "unknown industry scenario: {id}"),
            ConfigError::VmNotFound(name) => write!(f, "VM not found: {name}"),
            ConfigError::InvalidMagic => write!(f, "invalid .h1cfg magic (expected H1CF)"),
            ConfigError::UnsupportedVersion(v) => write!(f, "unsupported .h1cfg version: {v}"),
            ConfigError::TruncatedBlob => write!(f, "truncated or malformed .h1cfg blob"),
            ConfigError::CrcMismatch { expected, actual } => {
                write!(
                    f,
                    "CRC32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}"
                )
            }
            ConfigError::AllocationFailed => write!(f, "insufficient memory to decode .h1cfg"),
            ConfigError::Serialization(msg) => write!(f, "serialization error: {msg}"),
            ConfigError::DtcFailed(msg) => write!(f, "dtc compilation failed: {msg}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConfigError {}
