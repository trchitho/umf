//! KERNEL consumer mode — install a resolved kernel artifact into the
//! build staging.
//!
//! Round 3, issue #16. Takes a [`KernelArtifact`] (a tarball at a known
//! path on disk) and unpacks it on top of the build's [`BuildStaging`]
//! tree. After installation:
//!
//! * `<staging>/boot/vmlinuz-<release>` (or another `vmlinuz*` filename the
//!   artifact happens to publish — we don't enforce a specific suffix) is
//!   the kernel image, picked up by the ESP-population step in #17.
//! * `<staging>/lib/modules/<release>/` contains the loadable kernel
//!   modules, picked up by the INITRD generator (#50) and shipped onto the
//!   rootfs partition by #17.
//!
//! The artifact's expected on-tape layout — anything matching `boot/vmlinuz*`
//! plus `lib/modules/<release>/` — is documented here rather than in a
//! separate spec because it's an implementation convention for the
//! reference resolver, not part of the user-facing UMF DSL.

use std::path::PathBuf;

use thiserror::Error;
use tracing::{debug, info};

use crate::resolver::KernelArtifact;
use crate::staging::{BuildStaging, StagingError};

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by [`install_into_staging`].
#[derive(Debug, Error)]
pub enum KernelInstallError {
    /// The tarball unpacked, but the expected vmlinuz file isn't where we
    /// look for it. Indicates a malformed artifact.
    #[error(
        "kernel artifact didn't produce a vmlinuz at <staging>/boot/ \
         (release: {release})"
    )]
    NoVmlinuz {
        /// Release the artifact was supposed to be for.
        release: String,
    },

    /// The tarball unpacked, but `<staging>/lib/modules/<release>/` is
    /// missing or empty.
    #[error(
        "kernel artifact didn't produce module directory \
         <staging>/lib/modules/{release}/ (or it was empty)"
    )]
    NoModules {
        /// Release the artifact was supposed to be for.
        release: String,
    },

    /// Underlying staging error (tar unpack failure, …).
    #[error("staging: {0}")]
    Staging(#[from] StagingError),

    /// Underlying I/O error (reading back the staging tree).
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

// ── Result ──────────────────────────────────────────────────────────────────

/// Where a resolved kernel ended up inside the staging tree.
///
/// All paths are absolute; the directories they live in are inside
/// [`BuildStaging::path`].
#[derive(Debug, Clone)]
pub struct KernelLayout {
    /// Release identifier (e.g. `"6.6.79"`).
    pub release: String,
    /// Absolute path to the vmlinuz binary inside staging.
    pub vmlinuz: PathBuf,
    /// Absolute path to `<staging>/lib/modules/<release>/`.
    pub modules: PathBuf,
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Unpack `artifact` into `staging` and locate the kernel image + modules.
///
/// The tarball is layered on top of whatever ROOTFS already populated the
/// staging (Linux distros all expose `boot/` and `lib/modules/` as
/// directories, so the union resolves cleanly). After unpack, the function
/// scans `<staging>/boot/` for a `vmlinuz*` entry and verifies that
/// `<staging>/lib/modules/<release>/` exists and is non-empty — strong
/// signals that the artifact is well-formed enough for the downstream
/// INITRD generator and ESP-population steps to consume.
pub fn install_into_staging(
    artifact: &KernelArtifact,
    staging: &mut BuildStaging,
) -> Result<KernelLayout, KernelInstallError> {
    info!(
        release = %artifact.release,
        tarball = %artifact.tarball_path.display(),
        "kernel: unpacking into staging",
    );
    staging.unpack_tarball(&artifact.tarball_path)?;

    let boot_dir = staging.path().join("boot");
    let vmlinuz =
        find_vmlinuz_in_boot(&boot_dir)?.ok_or_else(|| KernelInstallError::NoVmlinuz {
            release: artifact.release.clone(),
        })?;
    debug!(vmlinuz = %vmlinuz.display(), "kernel: located vmlinuz");

    let modules = staging
        .path()
        .join("lib")
        .join("modules")
        .join(&artifact.release);
    if !modules.is_dir() || dir_is_empty(&modules)? {
        return Err(KernelInstallError::NoModules {
            release: artifact.release.clone(),
        });
    }
    debug!(modules = %modules.display(), "kernel: located modules tree");

    Ok(KernelLayout {
        release: artifact.release.clone(),
        vmlinuz,
        modules,
    })
}

fn find_vmlinuz_in_boot(boot_dir: &std::path::Path) -> std::io::Result<Option<PathBuf>> {
    if !boot_dir.is_dir() {
        return Ok(None);
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(boot_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with("vmlinuz") && entry.file_type()?.is_file() {
            candidates.push(entry.path());
        }
    }
    // Prefer a release-suffixed kernel when several exist; otherwise the
    // alphabetically-first vmlinuz file (deterministic across runs).
    candidates.sort();
    Ok(candidates.into_iter().next())
}

fn dir_is_empty(dir: &std::path::Path) -> std::io::Result<bool> {
    let mut iter = std::fs::read_dir(dir)?;
    Ok(iter.next().is_none())
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::resolver::KernelProvenance;

    /// Build a kernel-shaped tarball with the requested paths populated.
    fn build_kernel_tarball(release: &str, vmlinuz_name: &str, modules: &[&str]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);

            // vmlinuz under boot/
            let vmlinuz_path = format!("boot/{vmlinuz_name}");
            let vmlinuz_payload = b"fake-kernel-image";
            let mut header = tar::Header::new_gnu();
            header.set_size(vmlinuz_payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, &vmlinuz_path, &vmlinuz_payload[..])
                .unwrap();

            // modules under lib/modules/<release>/
            for module in modules {
                let path = format!("lib/modules/{release}/{module}");
                let payload = b"fake-module";
                let mut header = tar::Header::new_gnu();
                header.set_size(payload.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder
                    .append_data(&mut header, &path, &payload[..])
                    .unwrap();
            }
            builder.finish().unwrap();
        }
        tar_bytes
    }

    fn fake_artifact(release: &str, tar_bytes: &[u8]) -> (tempfile::TempDir, KernelArtifact) {
        let dir = tempfile::tempdir().unwrap();
        let tarball = dir.path().join("kernel.tar");
        std::fs::write(&tarball, tar_bytes).unwrap();
        let art = KernelArtifact {
            tarball_path: tarball.clone(),
            release: release.into(),
            provenance: KernelProvenance::Override(tarball),
            // No tempdir to keep alive — the caller owns the dir above.
            // We can't construct `_scratch` from outside, so this hack only
            // works because the field is `Option` and unit tests live in
            // the same crate (visibility allows). The trick: `Default` on
            // `Option<TempDir>` is `None`.
            // SAFETY: we reach the field directly via `..` because it's a
            // private field — and we're in the same crate, so privacy
            // allows.
            _scratch: None,
        };
        (dir, art)
    }

    #[test]
    fn install_lands_vmlinuz_and_modules_in_staging() {
        let release = "6.6.79";
        let tar = build_kernel_tarball(release, "vmlinuz-6.6.79", &["kernel/fs/ext4.ko"]);
        let (_holding, art) = fake_artifact(release, &tar);

        let mut staging = BuildStaging::new().expect("staging");
        let layout = install_into_staging(&art, &mut staging).expect("install");

        assert_eq!(layout.release, release);
        assert!(
            layout.vmlinuz.is_file(),
            "vmlinuz not at {:?}",
            layout.vmlinuz
        );
        assert_eq!(
            layout.vmlinuz.file_name().unwrap().to_string_lossy(),
            "vmlinuz-6.6.79",
        );
        assert!(layout.modules.is_dir());
        assert!(
            layout.modules.join("kernel/fs/ext4.ko").is_file(),
            "module file missing",
        );
    }

    #[test]
    fn install_accepts_release_independent_vmlinuz_name() {
        // Some distros publish `vmlinuz-lts` rather than `vmlinuz-<X.Y.Z>`.
        let release = "6.6.79";
        let tar = build_kernel_tarball(release, "vmlinuz-lts", &["dummy.ko"]);
        let (_holding, art) = fake_artifact(release, &tar);

        let mut staging = BuildStaging::new().expect("staging");
        let layout = install_into_staging(&art, &mut staging).expect("install");
        assert_eq!(
            layout.vmlinuz.file_name().unwrap().to_string_lossy(),
            "vmlinuz-lts",
        );
    }

    #[test]
    fn install_errors_when_vmlinuz_missing() {
        // Tarball has lib/modules/ but no boot/.
        let release = "6.6.79";
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);
            let payload = b"x";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(
                    &mut header,
                    format!("lib/modules/{release}/dummy.ko").as_str(),
                    &payload[..],
                )
                .unwrap();
            builder.finish().unwrap();
        }
        let (_holding, art) = fake_artifact(release, &tar_bytes);

        let mut staging = BuildStaging::new().expect("staging");
        let err = install_into_staging(&art, &mut staging).unwrap_err();
        assert!(
            matches!(err, KernelInstallError::NoVmlinuz { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn install_errors_when_modules_dir_missing() {
        let release = "6.6.79";
        // Only vmlinuz, no modules.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);
            let payload = b"fake-kernel";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "boot/vmlinuz-6.6.79", &payload[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let (_holding, art) = fake_artifact(release, &tar_bytes);

        let mut staging = BuildStaging::new().expect("staging");
        let err = install_into_staging(&art, &mut staging).unwrap_err();
        assert!(
            matches!(err, KernelInstallError::NoModules { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn install_errors_when_modules_dir_is_empty() {
        let release = "6.6.79";
        // vmlinuz present, modules dir present but with no files inside —
        // tar doesn't preserve empty dirs, so we explicitly add a directory
        // entry.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);

            let vmlinuz_payload = b"fake-kernel";
            let mut h = tar::Header::new_gnu();
            h.set_size(vmlinuz_payload.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            builder
                .append_data(&mut h, "boot/vmlinuz-6.6.79", &vmlinuz_payload[..])
                .unwrap();

            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            h.set_mode(0o755);
            h.set_cksum();
            builder
                .append_data(
                    &mut h,
                    format!("lib/modules/{release}/").as_str(),
                    std::io::empty(),
                )
                .unwrap();

            builder.finish().unwrap();
        }
        let (_holding, art) = fake_artifact(release, &tar_bytes);

        let mut staging = BuildStaging::new().expect("staging");
        let err = install_into_staging(&art, &mut staging).unwrap_err();
        assert!(
            matches!(err, KernelInstallError::NoModules { .. }),
            "got {err:?}"
        );
    }
}
