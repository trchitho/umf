//! Filesystem writers for UMF runtime-config directives.
//!
//! Shared between the container target (writes into a synthesised
//! upper-dir that gets packaged as a layer) and the bootable pipeline
//! (writes into the build staging directory). Both produce
//! the same on-disk file shapes for `HOSTNAME` / `LOCALE` / `TIMEZONE`
//! / `ENABLE` / `DISABLE`; only the surrounding orchestration differs.
//!
//! ## What's NOT here
//!
//! `EXPOSE` — the container target maps it to image-config
//! `ExposedPorts` (no filesystem change), while a bootable build emits
//! actual nftables rules. The implementations don't share enough to
//! factor; each pipeline owns its own EXPOSE handler.
//!
//! Per-target `DISABLE` behaviour for **OpenRC** also differs:
//! - A bootable build physically removes `/etc/runlevels/default/<unit>`
//!   from the staging tree.
//! - Container target writes an OCI whiteout marker
//!   (`.wh.<unit>`) so the runtime overlay deletes the lower-layer
//!   entry at mount time.
//!
//! Both produce equivalent runtime effect; the marker shape differs
//! because container layers are stacked on top of an existing image
//! while a bootable build's staging directory IS the rootfs being built.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

/// Init system selected by `ENTRYPOINT systemd` / `openrc`.
///
/// Determines the symlink convention used for `ENABLE`/`DISABLE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitSystem {
    /// systemd — units linked under
    /// `/etc/systemd/system/multi-user.target.wants/`.
    Systemd,
    /// OpenRC — units linked under `/etc/runlevels/default/`.
    OpenRc,
}

/// `HOSTNAME <value>` → write `etc/hostname` under `root`.
///
/// Idempotent: overwrites any existing file.
///
/// # Errors
/// Filesystem failure (create_dir_all or write).
pub fn write_hostname(root: &Path, value: &str) -> std::io::Result<()> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let mut f = fs::File::create(etc.join("hostname"))?;
    writeln!(f, "{value}")
}

/// `LOCALE <value>` → write `etc/locale.conf` under `root` (systemd
/// convention: `LANG=<value>`).
///
/// # Errors
/// Filesystem failure.
pub fn write_locale(root: &Path, value: &str) -> std::io::Result<()> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let mut f = fs::File::create(etc.join("locale.conf"))?;
    writeln!(f, "LANG={value}")
}

/// `TIMEZONE <iana-zone>` → write `etc/timezone` (plain text) AND
/// `etc/localtime` (relative symlink → `../usr/share/zoneinfo/<zone>`)
/// under `root`.
///
/// The symlink is *relative* so it resolves correctly inside the
/// image's rootfs regardless of the mount-namespace setup. The base
/// image is expected to carry the zoneinfo files; a dangling symlink
/// is the operator's problem to fix.
///
/// Replaces an existing `etc/localtime` if present (so reapplying the
/// directive is idempotent).
///
/// # Errors
/// Filesystem failure.
pub fn write_timezone(root: &Path, zone: &str) -> std::io::Result<()> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let localtime = etc.join("localtime");
    if localtime.exists() || localtime.is_symlink() {
        fs::remove_file(&localtime)?;
    }
    let link_target = format!("../usr/share/zoneinfo/{zone}");
    std::os::unix::fs::symlink(&link_target, &localtime)?;
    fs::write(etc.join("timezone"), format!("{zone}\n"))
}

/// `ENABLE <unit>` → drop the standard "wants" symlink under `root`
/// for the given init system.
///
/// - **systemd**: `etc/systemd/system/multi-user.target.wants/<unit>` →
///   `/usr/lib/systemd/system/<unit>` (absolute — what `systemctl
///   enable` does).
/// - **OpenRC**: `etc/runlevels/default/<unit>` → `/etc/init.d/<unit>`
///   (absolute — what `rc-update add <unit> default` does).
///
/// Replaces any existing symlink at the destination so reapplying is
/// idempotent.
///
/// # Errors
/// Filesystem failure.
pub fn write_enable_link(root: &Path, init: InitSystem, unit: &str) -> std::io::Result<()> {
    let (dir_rel, target) = enable_paths(init, unit);
    let dir = root.join(&dir_rel);
    fs::create_dir_all(&dir)?;
    let link = dir.join(unit);
    if link.exists() || link.is_symlink() {
        fs::remove_file(&link)?;
    }
    std::os::unix::fs::symlink(&target, &link)
}

/// `DISABLE <unit>` on systemd → drop a mask symlink
/// `etc/systemd/system/<unit>` → `/dev/null`. systemd recognises this
/// shape as "masked"; it overrides any pre-enabled wants in the
/// lower image without needing to physically remove the lower entry.
///
/// # Errors
/// Filesystem failure.
pub fn write_systemd_mask(root: &Path, unit: &str) -> std::io::Result<()> {
    let dir = root.join("etc/systemd/system");
    fs::create_dir_all(&dir)?;
    let link = dir.join(unit);
    if link.exists() || link.is_symlink() {
        fs::remove_file(&link)?;
    }
    std::os::unix::fs::symlink(PathBuf::from("/dev/null"), &link)
}

/// Write an OCI image-spec whiteout marker at `relative_path` under
/// `root`. The marker filename is `.wh.<basename>` per the OCI image
/// layer-filesystem changes spec; the runtime overlay reads it as a
/// deletion of the lower-layer entry.
///
/// Used by the container-target build path to encode `DISABLE` on
/// OpenRC (where we can't physically remove the lower image's
/// `etc/runlevels/default/<unit>` symlink from a container layer).
///
/// # Errors
/// Filesystem failure if `relative_path`'s parent can't be created or
/// the marker can't be written.
pub fn write_oci_whiteout(root: &Path, relative_path: &str) -> std::io::Result<()> {
    let trimmed = relative_path.trim_start_matches('/');
    let path = Path::new(trimmed);
    let parent_rel = path.parent().unwrap_or(Path::new(""));
    let filename = path
        .file_name()
        .ok_or_else(|| std::io::Error::other("whiteout path has no filename"))?
        .to_string_lossy()
        .into_owned();
    let parent_dir = root.join(parent_rel);
    fs::create_dir_all(&parent_dir)?;
    fs::write(parent_dir.join(format!(".wh.{filename}")), b"")
}

/// Where the enable symlink lives + what it points at, per init system.
/// Pure function — useful for tests that want to assert the convention
/// without writing to disk.
#[must_use]
pub fn enable_paths(init: InitSystem, unit: &str) -> (PathBuf, PathBuf) {
    match init {
        InitSystem::Systemd => (
            PathBuf::from("etc/systemd/system/multi-user.target.wants"),
            PathBuf::from(format!("/usr/lib/systemd/system/{unit}")),
        ),
        InitSystem::OpenRc => (
            PathBuf::from("etc/runlevels/default"),
            PathBuf::from(format!("/etc/init.d/{unit}")),
        ),
    }
}

#[cfg(test)]
mod tests;
