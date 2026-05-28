//! Errors produced while projecting a bootable-OS OCI image into a block.

use std::io;

use thiserror::Error;

use crate::filesystem::FilesystemError;

/// Errors from the disk projector.
#[derive(Debug, Error)]
pub enum CompileError {
    /// `BOOTLOADER none` builds a UKI, which requires `ukify`.
    #[error(
        "BOOTLOADER none builds a UKI, which requires `ukify` (systemd-ukify) on PATH; install systemd-ukify"
    )]
    UkifyUnavailable,

    /// A `ukify` invocation failed.
    #[error("ukify: {0}")]
    UkifyFailed(String),

    /// The configured disk size can't hold the ESP plus GPT overhead.
    #[error("disk size {disk} bytes too small; need at least {required} bytes for the ESP + GPT")]
    DiskTooSmall {
        /// Requested size.
        disk: u64,
        /// Minimum needed.
        required: u64,
    },

    /// ROOTFS partition (squashfs) emit error.
    #[error("rootfs filesystem: {0}")]
    Filesystem(#[from] FilesystemError),

    /// GPT table emission error.
    #[error("gpt: {0}")]
    Gpt(#[from] gpt::GptError),

    /// Protective-MBR write error.
    #[error("mbr: {0}")]
    Mbr(#[from] gpt::mbr::MBRError),

    /// I/O error during projection (includes FAT/ESP errors, which `fatfs`
    /// surfaces as [`io::Error`]).
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
}
