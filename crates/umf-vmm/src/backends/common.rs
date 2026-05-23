//! Shared utilities the per-backend modules reach into.
//!
//! Currently just the spec-input validation: both backends want to
//! fail fast when the disk / firmware / kernel paths the caller
//! supplied don't exist on disk, rather than handing those errors off
//! to the VMM binary and parsing whatever it prints to stderr.

use std::path::Path;

use crate::error::VmError;
use crate::runtime::{BootSource, VmSpec};

/// Validate that every path the spec references actually exists and
/// is a regular file. Surfaces typed [`VmError::InputUnusable`] so the
/// CLI can format a precise diagnostic.
pub(crate) fn validate_spec_inputs(spec: &VmSpec) -> Result<(), VmError> {
    match &spec.boot {
        BootSource::Disk { path, firmware } => {
            ensure_readable(path, "disk image")?;
            if let Some(fw) = firmware {
                ensure_readable(fw, "firmware")?;
            }
        }
        BootSource::DirectKernel { kernel, initrd, .. } => {
            ensure_readable(kernel, "kernel image")?;
            ensure_readable(initrd, "initramfs")?;
        }
    }
    Ok(())
}

fn ensure_readable(path: &Path, label: &str) -> Result<(), VmError> {
    if !path.exists() {
        return Err(VmError::InputUnusable {
            path: path.to_path_buf(),
            reason: format!("{label} not found"),
        });
    }
    if !path.is_file() {
        return Err(VmError::InputUnusable {
            path: path.to_path_buf(),
            reason: format!("{label} is not a regular file"),
        });
    }
    Ok(())
}
