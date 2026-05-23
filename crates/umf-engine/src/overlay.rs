//! Overlayfs setup so RUN-step writes land in a captured upper-dir.
//!
//! Wrap an existing bundle's rootfs with a kernel overlayfs mount whose
//! upper-dir we can later snapshot and pack into a layer.
//!
//! ## Why overlay
//!
//! Without an overlay, RUN-step writes would mutate the bundle's
//! `rootfs/` directly. That's fine for a one-shot smoke test but useless
//! for layer caching — there'd be no diff to pack into a new layer.
//! With an overlay, the bundle's `rootfs/` becomes the read-only lower
//! and writes land in a separate upper-dir that we capture verbatim
//! after the container exits.
//!
//! ## Rootful vs rootless
//!
//! Kernel overlayfs is unrestricted only for root or processes with
//! `CAP_SYS_ADMIN`. Rootless overlay needs either kernel 5.11+
//! mount-setattr support inside a user namespace (set up by the
//! container runtime, not us) or `fuse-overlayfs` as a userspace
//! fallback. Phase A of #75 ships the rootful path; the rootless path
//! lands in a follow-up.

use std::path::{Path, PathBuf};

use nix::mount::{MntFlags, MsFlags, mount, umount2};
use tempfile::TempDir;

use crate::error::EngineError;

/// A mounted overlayfs whose upper-dir captures the filesystem diff.
///
/// Dropping the value attempts an unmount via `umount2(MNT_DETACH)` and
/// removes the staging tempdir. If the runtime is still using the mount
/// when `Overlay` is dropped, the detach is lazy — the kernel cleans
/// the mount when the last reference closes. The upper-dir is moved
/// out beforehand (see [`Self::persist_upper`]) if the caller wants to
/// retain the captured diff.
#[derive(Debug)]
pub struct Overlay {
    /// Drop guard for the overlay staging directory. Holds
    /// `upper/`, `work/`, `merged/` until [`Self::persist_upper`] or
    /// drop.
    tempdir: Option<TempDir>,
    /// `tempdir/merged/` — what the container runtime sees as its
    /// rootfs.
    merged: PathBuf,
    /// `tempdir/upper/` — captures writes.
    upper: PathBuf,
    /// `tempdir/work/` — overlayfs scratch (kernel requirement).
    work: PathBuf,
    /// Whether overlay is currently mounted (we can drop the
    /// `Overlay` either before or after an explicit unmount).
    mounted: bool,
}

impl Overlay {
    /// Mount an overlayfs with `lowers` as the read-only layer stack.
    ///
    /// `lowers` is ordered **top → bottom** (first entry takes precedence
    /// over later ones). For a single-lower mount, pass a slice of length 1.
    /// For stacked builds (one lower per RUN-step diff plus a base
    /// rootfs at the bottom), pass them in that order.
    ///
    /// Creates a fresh tempdir holding `upper/`, `work/`, and `merged/`,
    /// then issues `mount -t overlay`. The caller points the container's
    /// spec at [`Self::merged`] before running.
    ///
    /// # Errors
    /// - `lowers` is empty (overlayfs requires at least one lowerdir).
    /// - Filesystem or mount syscall failure. The most common failure on a
    ///   developer machine is "operation not permitted" — kernel overlayfs
    ///   requires `CAP_SYS_ADMIN`. Rootless setups need fuse-overlayfs or
    ///   a wrapping user namespace.
    pub fn mount(lowers: &[&Path]) -> Result<Self, EngineError> {
        if lowers.is_empty() {
            return Err(EngineError::runtime(
                "Overlay::mount requires at least one lower directory",
                None,
            ));
        }

        let tempdir = TempDir::new()?;
        let upper = tempdir.path().join("upper");
        let work = tempdir.path().join("work");
        let merged = tempdir.path().join("merged");
        std::fs::create_dir_all(&upper)?;
        std::fs::create_dir_all(&work)?;
        std::fs::create_dir_all(&merged)?;

        // Build the lowerdir string. Overlayfs uses `:` as the separator;
        // we don't quote (paths with `:` would break, but no recipe-emitted
        // path should contain one — and we'd notice immediately).
        let lowerdir = lowers
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(":");
        let options = format!(
            "lowerdir={lowerdir},upperdir={},workdir={}",
            upper.display(),
            work.display(),
        );
        mount(
            Some("overlay"),
            &merged,
            Some("overlay"),
            MsFlags::empty(),
            Some(options.as_str()),
        )
        .map_err(|e| {
            EngineError::runtime(
                format!(
                    "overlayfs mount failed (lowers=[{lowerdir}], upper={}, work={}, merged={}): {}. \
                    Kernel overlayfs needs CAP_SYS_ADMIN. \
                    Rootless overlay support is a follow-up to issue #75.",
                    upper.display(),
                    work.display(),
                    merged.display(),
                    e,
                ),
                Some(Box::new(e)),
            )
        })?;

        Ok(Self {
            tempdir: Some(tempdir),
            merged,
            upper,
            work,
            mounted: true,
        })
    }

    /// The merged path the runtime should treat as its rootfs.
    #[must_use]
    pub fn merged(&self) -> &Path {
        &self.merged
    }

    /// The upper-dir path. Reads from here to package the captured
    /// diff as a layer.
    #[must_use]
    pub fn upper(&self) -> &Path {
        &self.upper
    }

    /// Unmount the overlay. Idempotent; safe to call before drop.
    ///
    /// # Errors
    /// Surfaces `umount2` failures other than "already unmounted".
    pub fn unmount(&mut self) -> Result<(), EngineError> {
        if !self.mounted {
            return Ok(());
        }
        umount2(&self.merged, MntFlags::MNT_DETACH).map_err(|e| {
            EngineError::runtime(
                format!("umount2({}) failed: {}", self.merged.display(), e),
                Some(Box::new(e)),
            )
        })?;
        self.mounted = false;
        Ok(())
    }

    /// Unmount the overlay and move the upper-dir into a caller-owned
    /// tempdir, returning a [`PersistedUpper`] guard.
    ///
    /// The captured diff outlives this `Overlay` (which is consumed) and
    /// stays on disk until the returned [`PersistedUpper`] is dropped.
    /// Use this when the upper-dir needs to be retained for layer
    /// packaging or for stacking under future overlays.
    ///
    /// # Errors
    /// Surfaces unmount and rename failures.
    pub fn persist_upper(mut self) -> Result<PersistedUpper, EngineError> {
        self.unmount()?;
        let persist = TempDir::new()?;
        let dst = persist.path().join("upper");
        std::fs::rename(&self.upper, &dst)?;
        // We've extracted the upper; let the staging tempdir drop normally
        // (it now only contains the work/ + merged/ directories).
        self.tempdir = None;
        Ok(PersistedUpper {
            _tempdir: persist,
            path: dst,
        })
    }

    /// Borrow the work-dir path (overlayfs scratch). Exposed mostly for
    /// diagnostics; callers don't usually need it.
    #[must_use]
    pub fn work(&self) -> &Path {
        &self.work
    }
}

impl Drop for Overlay {
    fn drop(&mut self) {
        // Best-effort cleanup. Ignore errors — Drop can't propagate, and
        // a leftover mount is the kernel's problem (it cleans up when
        // the last fd closes).
        let _ = self.unmount();
    }
}

/// A captured overlayfs upper-dir, owned by a tempdir whose lifetime is
/// tied to this wrapper.
///
/// Returned by [`Overlay::persist_upper`]; drop it to delete the upper
/// from disk. Use [`Self::path`] to get the directory's path (e.g. to
/// pack it as a layer or stack it as a lower under future overlays).
#[derive(Debug)]
pub struct PersistedUpper {
    /// Drop guard. The captured upper-dir lives at `_tempdir/upper/`.
    _tempdir: TempDir,
    /// Absolute path to the captured upper directory.
    path: PathBuf,
}

impl PersistedUpper {
    /// Path to the captured upper directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Wrap a caller-owned tempdir + directory path into a
    /// `PersistedUpper`-shaped guard.
    ///
    /// Used by build orchestrators that synthesise an upper-dir
    /// out-of-band (e.g. for `ADD` steps, which copy files directly
    /// into a fresh directory rather than capturing the diff of a
    /// container run) and want it to integrate with the rest of the
    /// upper-dir plumbing.
    ///
    /// The caller is responsible for guaranteeing that `path` lives
    /// under `tempdir` — drop semantics rely on it.
    #[must_use]
    pub fn from_owned_tempdir(tempdir: TempDir, path: PathBuf) -> Self {
        Self {
            _tempdir: tempdir,
            path,
        }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fs;

    /// Whether the current process is plausibly able to mount overlayfs.
    /// Conservative: returns true only if we're root. Rootless detection
    /// (kernel 5.11+ unprivileged mount setattr) is left as a follow-up
    /// since it requires probing rather than a uid check.
    fn can_mount_overlay() -> bool {
        nix::unistd::Uid::current().is_root()
    }

    #[test]
    fn overlay_mount_smoke() {
        if !can_mount_overlay() {
            eprintln!("skipping overlay_mount_smoke: needs root");
            return;
        }
        let lower = TempDir::new().expect("lower tempdir");
        fs::write(lower.path().join("hello"), b"lower\n").expect("write lower");

        let overlay = Overlay::mount(&[lower.path()]).expect("overlay mount");
        // Merged should see the lower file.
        assert_eq!(
            fs::read(overlay.merged().join("hello")).expect("read merged"),
            b"lower\n"
        );

        // Write through the merged dir → ends up in the upper.
        fs::write(overlay.merged().join("new"), b"upper\n").expect("write merged");
        let persisted = overlay.persist_upper().expect("persist upper");
        assert_eq!(
            fs::read(persisted.path().join("new")).expect("read upper"),
            b"upper\n"
        );
    }
}
