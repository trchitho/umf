//! Mount erofs-encoded lower layers as overlayfs lowers (issue #95).
//!
//! `umf-oci`'s [`erofs`](umf_oci::erofs) module encodes each base OCI
//! layer into a content-addressed `.erofs` file in the layout cache.
//! This module mounts those files read-only so the build's overlay can
//! stack them as lowers instead of unpacking every layer into a
//! directory tree on every build.
//!
//! ## Why shell out to `mount`
//!
//! An erofs image is a regular file, and the raw `mount(2)` syscall
//! expects a block device for a file-backed filesystem. The `mount(8)`
//! binary transparently sets up (and, on `umount`, auto-clears) a loop
//! device for `-o loop`, which works across kernels. So — mirroring the
//! `fuse-overlayfs` shell-out in [`crate::overlay`] — we drive `mount` /
//! `umount` rather than the syscall directly.
//!
//! ## Privilege
//!
//! Mounting erofs needs `CAP_SYS_ADMIN`; [`mount_available`] gates on
//! root + erofs being registered in the kernel. Builds run rootful, so
//! this holds; rootless callers fall back to the unpack path upstream.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use nix::mount::{MntFlags, umount2};
use tempfile::TempDir;
use tracing::debug;

use crate::error::EngineError;

/// Whether this host can mount erofs: running as root and the erofs
/// filesystem is registered in the kernel (module loaded or built in).
/// Probed once and memoized.
#[must_use]
pub fn mount_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        if !nix::unistd::Uid::current().is_root() {
            return false;
        }
        // `/proc/filesystems` lists registered filesystems, one per line,
        // with the fs name in the last column (a leading `nodev` marker
        // for pseudo filesystems). erofs is block/loop-backed → no marker.
        std::fs::read_to_string("/proc/filesystems")
            .map(|s| s.split_whitespace().any(|tok| tok == "erofs"))
            .unwrap_or(false)
    })
}

/// A set of erofs layer images mounted read-only, newest layer first.
///
/// Each mountpoint is exposed via [`Self::mountpoints`] for use as an
/// overlayfs lower stack. Dropping the value unmounts every layer (which
/// also releases the loop devices `mount -o loop` set up) and removes the
/// mountpoint tempdir — the same teardown discipline as [`crate::overlay::Overlay`].
#[derive(Debug)]
pub struct MountedErofsLayers {
    /// Drop guard for the directory holding the per-layer mountpoints.
    _tempdir: TempDir,
    /// Absolute mountpoint paths, in the order requested (newest first).
    mountpoints: Vec<PathBuf>,
}

impl MountedErofsLayers {
    /// Mount each erofs file in `erofs_paths` read-only, in order.
    ///
    /// `erofs_paths` is the lower stack **top → bottom** (newest layer
    /// first) — pass it in the order overlayfs expects its `lowerdir`
    /// list. The returned [`Self::mountpoints`] preserve that order.
    ///
    /// # Errors
    /// [`EngineError::Runtime`] if a `mount` invocation fails. On any
    /// failure, layers mounted so far are unmounted before returning, so
    /// a partial mount never leaks.
    pub fn mount(erofs_paths: &[PathBuf]) -> Result<Self, EngineError> {
        let tempdir = TempDir::new()?;
        let mut mountpoints: Vec<PathBuf> = Vec::with_capacity(erofs_paths.len());

        for (i, erofs) in erofs_paths.iter().enumerate() {
            let mp = tempdir.path().join(format!("layer{i}"));
            std::fs::create_dir_all(&mp)?;
            let out = Command::new("mount")
                .arg("-t")
                .arg("erofs")
                .arg("-o")
                .arg("ro,loop")
                .arg(erofs)
                .arg(&mp)
                .output()
                .map_err(|e| {
                    EngineError::runtime(format!("spawning mount(8): {e}"), Some(Box::new(e)))
                });
            let out = match out {
                Ok(o) => o,
                Err(e) => {
                    unmount_all(&mountpoints);
                    return Err(e);
                }
            };
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                unmount_all(&mountpoints);
                return Err(EngineError::runtime(
                    format!(
                        "mount -t erofs {} {} failed (status={}): {stderr}",
                        erofs.display(),
                        mp.display(),
                        out.status,
                    ),
                    None,
                ));
            }
            mountpoints.push(mp);
        }

        debug!(layers = mountpoints.len(), "erofs lowers mounted");
        Ok(Self {
            _tempdir: tempdir,
            mountpoints,
        })
    }

    /// The mounted layer paths, top → bottom (newest first) — ready to
    /// pass as an overlayfs lower stack.
    #[must_use]
    pub fn mountpoints(&self) -> Vec<&Path> {
        self.mountpoints.iter().map(PathBuf::as_path).collect()
    }
}

impl Drop for MountedErofsLayers {
    fn drop(&mut self) {
        unmount_all(&self.mountpoints);
    }
}

/// Unmount each mountpoint best-effort (reverse order). Tries `umount(8)`
/// first — it releases the auto-allocated loop device — then falls back
/// to a lazy `umount2(MNT_DETACH)`. Errors are ignored: a leftover mount
/// is the kernel's problem once the last reference closes.
fn unmount_all(mountpoints: &[PathBuf]) {
    for mp in mountpoints.iter().rev() {
        let umounted = Command::new("umount")
            .arg(mp)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if !umounted {
            let _ = umount2(mp, MntFlags::MNT_DETACH);
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::process::Command;

    /// Build a one-file erofs image at `out` from `mkfs.erofs` reading a
    /// directory. Returns false (skip) if the host can't encode/mount.
    fn make_erofs(out: &Path, name: &str, contents: &str) -> bool {
        if !mount_available() || !umf_oci::erofs::encoder_available() {
            return false;
        }
        let src = tempfile::tempdir().expect("src");
        std::fs::write(src.path().join(name), contents).expect("write");
        let status = Command::new("mkfs.erofs")
            .arg(out)
            .arg(src.path())
            .status()
            .expect("mkfs.erofs");
        assert!(status.success(), "mkfs.erofs failed");
        true
    }

    #[test]
    fn mounts_layers_and_unmounts_on_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let erofs = dir.path().join("a.erofs");
        if !make_erofs(&erofs, "hello", "erofs-content\n") {
            eprintln!("skipping erofs mount test: needs root + erofs + mkfs.erofs");
            return;
        }
        let mounted = MountedErofsLayers::mount(&[erofs]).expect("mount");
        let mps = mounted.mountpoints();
        assert_eq!(mps.len(), 1);
        let body = std::fs::read_to_string(mps[0].join("hello")).expect("read");
        assert_eq!(body, "erofs-content\n");
        let mp = mps[0].to_path_buf();
        drop(mounted);
        // After drop the mountpoint dir is gone (tempdir removed).
        assert!(!mp.exists(), "mountpoint should be cleaned up after drop");
    }
}
