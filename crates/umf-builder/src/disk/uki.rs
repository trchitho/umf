//! UKI (Unified Kernel Image) assembly for `BOOTLOADER none` builds.
//!
//! With no bootloader, the firmware can't supply a kernel command line or
//! initrd — so they must be embedded. A UKI wraps the kernel, the
//! (optional) initramfs, and the cmdline into a single `systemd-stub`
//! `.efi` the firmware boots directly from the ESP fallback path. UMF
//! assembles it at build time with `ukify`, using ukify's default
//! systemd-stub. This is the consuming-build half of Strategy X: the
//! kernel artifact stays a plain `vmlinuz` and is wrapped here, where the
//! cmdline (`root=`, `init=`) and initramfs are known.

use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use tempfile::TempDir;

use crate::disk::DiskBuildError;

/// Whether `ukify` (systemd-ukify) is on `PATH`. Memoized. `BOOTLOADER none`
/// requires it — there is no fallback, since a UKI is the only way to boot
/// with no bootloader.
#[must_use]
pub(super) fn ukify_available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        Command::new("ukify")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

/// Assemble a UKI from `vmlinuz` + optional `initrd` bytes + `cmdline` via
/// `ukify build`, returning the resulting `.efi` bytes. Uses ukify's
/// default systemd-stub.
///
/// # Errors
/// [`DiskBuildError::UkifyUnavailable`] when `ukify` isn't on `PATH`;
/// [`DiskBuildError::UkifyFailed`] when the `ukify` invocation fails.
pub(super) fn build_uki(
    vmlinuz: &Path,
    initrd: Option<&[u8]>,
    cmdline: &str,
    uname: &str,
) -> Result<Vec<u8>, DiskBuildError> {
    if !ukify_available() {
        return Err(DiskBuildError::UkifyUnavailable);
    }

    let tmp = TempDir::new()?;
    let out = tmp.path().join("uki.efi");

    let mut cmd = Command::new("ukify");
    cmd.arg("build")
        .arg("--linux")
        .arg(vmlinuz)
        .arg("--cmdline")
        .arg(cmdline)
        // Pass the kernel release explicitly (we know it from the kernel
        // layout) so ukify doesn't scrape it out of the `vmlinuz` PE — which
        // both avoids a redundant read and lets the build proceed when the
        // kernel image isn't introspectable.
        .arg("--uname")
        .arg(uname)
        .arg("--output")
        .arg(&out);

    // The initramfs is embedded as the `.initrd` section; absent for the
    // appliance shape (binary ENTRYPOINT), where the kernel execs `init=`
    // directly off the root partition.
    if let Some(bytes) = initrd {
        let initrd_path = tmp.path().join("initrd.img");
        std::fs::write(&initrd_path, bytes)?;
        cmd.arg("--initrd").arg(&initrd_path);
    }

    let output = cmd
        .output()
        .map_err(|e| DiskBuildError::UkifyFailed(format!("spawning ukify: {e}")))?;
    if !output.status.success() {
        return Err(DiskBuildError::UkifyFailed(format!(
            "ukify build failed (status={}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim(),
        )));
    }

    Ok(std::fs::read(&out)?)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// `ukify` wraps a (here, fake) kernel + cmdline into a PE/EFI binary;
    /// the `.cmdline` section carries the command line verbatim. Gated on
    /// `ukify` being installed.
    #[test]
    fn build_uki_produces_efi_embedding_the_cmdline() {
        if !ukify_available() {
            eprintln!("skipping build_uki test: ukify (systemd-ukify) not installed");
            return;
        }
        let tmp = TempDir::new().expect("tempdir");
        // ukify only reads the kernel as bytes to embed; a placeholder is
        // fine for asserting the wrapping mechanics.
        let vmlinuz = tmp.path().join("vmlinuz");
        std::fs::write(&vmlinuz, b"fake-kernel-image").expect("write vmlinuz");

        let cmdline = "root=/dev/vda2 rootfstype=squashfs ro init=/myapp";
        let uki = build_uki(&vmlinuz, None, cmdline, "7.0").expect("build uki");

        // A UKI is a PE binary → starts with the `MZ` DOS magic.
        assert_eq!(&uki[..2], b"MZ", "UKI must be a PE/EFI binary");
        // The cmdline is embedded verbatim in the `.cmdline` section; it
        // appears in the raw image bytes.
        let needle = cmdline.as_bytes();
        assert!(
            uki.windows(needle.len()).any(|w| w == needle),
            "UKI must embed the cmdline (init=/myapp …)"
        );
    }
}
