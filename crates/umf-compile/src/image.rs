//! Image → block orchestration: project a bootable-OS OCI image resident in a
//! layout into a disk, reading only the image — its layers plus the
//! `org.imagilux.umf.*` boot manifest. No recipe, no second resolution.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tempfile::TempDir;
use tracing::{info, warn};
use umf_core::architecture::Architecture;
use umf_core::l0::L0Kind;
use umf_core::label;
use umf_oci::materialize::materialize_layers;
use umf_oci::registry::{ImageLayout, RegistryError};

use crate::error::CompileError;
use crate::partition::{DiskGeometry, DiskInputs, DiskProjection, project_disk};

/// Outcome of compiling a bootable-OS image into a disk.
#[derive(Debug, Clone)]
pub struct CompileReport {
    /// Manifest digest of the source image — the block-cache key.
    pub source_digest: String,
    /// Geometry + partition offsets of the produced disk.
    pub projection: DiskProjection,
    /// Entrypoint mode from the boot manifest (`systemd` / `openrc` /
    /// `appliance` / `none`).
    pub entrypoint: String,
    /// Boot-packaging flavor applied (`systemd-boot` / `uki`).
    pub flavor: String,
}

/// Project the bootable-OS image `reference` (resident in `layout`) into a disk
/// at `out`. Reads the boot manifest + the image's layers; gated on
/// `org.imagilux.umf.type=bootable`.
///
/// `bootloader_override` supplies an explicit bootloader `.efi`; when `None` and
/// the manifest names a classic bootloader, the host install is probed.
pub fn compile_image(
    layout: &ImageLayout,
    reference: &str,
    out: &Path,
    geometry: DiskGeometry,
    bootloader_override: Option<&Path>,
) -> Result<CompileReport, CompileError> {
    let entry = layout
        .lookup_ref(reference)?
        .ok_or_else(|| RegistryError::NotFound(reference.to_string()))?;

    let manifest: Manifest = serde_json::from_slice(&layout.read_blob(&entry.digest)?)?;
    if manifest.is_index() {
        return Err(CompileError::ImageIndex(reference.to_string()));
    }
    let config: ConfigDoc = serde_json::from_slice(&layout.read_blob(&manifest.config.digest)?)?;
    let labels = &config.config.labels;

    // Gate: only `type=bootable` images project to a disk.
    let kind = labels
        .get(label::TYPE)
        .map(String::as_str)
        .unwrap_or("unknown");
    if L0Kind::from_label(kind) != L0Kind::Bootable {
        return Err(CompileError::NotBootable {
            reference: reference.to_string(),
            kind: kind.to_string(),
        });
    }

    // Materialize the rootfs layer(s) (whiteout-aware) into a scratch dir.
    let rootfs = TempDir::new()?;
    let layer_digests: Vec<&str> = manifest.layers.iter().map(|d| d.digest.as_str()).collect();
    materialize_layers(layout, &layer_digests, rootfs.path())?;

    // Read the boot manifest.
    let vmlinuz_rel = require_label(labels, label::KERNEL_VMLINUZ)?;
    let kernel_release = require_label(labels, label::KERNEL_RELEASE)?;
    // Boot packaging the projector applies (the flavor LABEL). Absent ⇒ default
    // to classic systemd-boot with a warning. Pre-0.5.0 images carry the legacy
    // `org.imagilux.umf.bootloader` label instead; fall back to it, mapping
    // `none` ⇒ `uki`, so those images still project.
    let flavor = match labels.get(label::FLAVOR) {
        Some(f) => f.as_str(),
        None => match labels.get("org.imagilux.umf.bootloader") {
            Some(legacy) if legacy == "none" => "uki",
            Some(legacy) => legacy.as_str(),
            None => {
                warn!(
                    reference,
                    "no `{}` label on the image; defaulting to `systemd-boot` (classic) — \
                     rebuild with `LABEL org.imagilux.umf.flavor=systemd-boot|uki` to be explicit",
                    label::FLAVOR,
                );
                "systemd-boot"
            }
        },
    };
    let entrypoint = labels
        .get(label::ENTRYPOINT)
        .map(String::as_str)
        .unwrap_or("systemd");
    let extra_cmdline = labels
        .get(label::KERNEL_CMDLINE)
        .map(String::as_str)
        .unwrap_or("");

    // The projector only writes a squashfs ROOTFS partition (see
    // `filesystem::write_squashfs_from_dir`). An image declaring any other
    // `rootfs.fs` would otherwise silently compile to squashfs — and boot with
    // a cmdline claiming `rootfstype=squashfs` regardless — so reject it rather
    // than misrepresent the filesystem. Absent ⇒ squashfs (the historical
    // default, kept for images emitted before the label was read).
    if let Some(rootfs_fs) = labels.get(label::ROOTFS_FS) {
        if rootfs_fs != "squashfs" {
            return Err(CompileError::Io(std::io::Error::other(format!(
                "boot-manifest label `{}` is `{rootfs_fs}`, but the projector only writes a \
                 squashfs ROOTFS partition (ext4 / erofs are not implemented); rebuild with \
                 the default squashfs rootfs",
                label::ROOTFS_FS,
            ))));
        }
    }

    // `kernel_release` and `extra_cmdline` are interpolated into the loader
    // entry / UKI cmdline; a newline would inject extra bootloader directives.
    reject_control_chars(label::KERNEL_RELEASE, kernel_release)?;
    reject_control_chars(label::KERNEL_CMDLINE, extra_cmdline)?;

    // `kernel.vmlinuz` / `initramfs` are untrusted image labels used as
    // filesystem paths — contain them to the materialized rootfs so a malicious
    // image can't read a host file (`..`, absolute, or a symlink pointing out).
    let vmlinuz = rootfs_subpath(rootfs.path(), label::KERNEL_VMLINUZ, vmlinuz_rel)?;
    // The resolved *basename* is interpolated verbatim into the systemd-boot
    // loader entry (`linux /<name>`). `rootfs_subpath` confines the path inside
    // the rootfs but places no constraint on the filename charset, and a Linux
    // filename may legally carry a newline — so a malicious image could plant
    // `vmlinuz\noptions …` and inject an extra loader directive. Guard it like
    // the cmdline values above.
    reject_filename_control_chars(label::KERNEL_VMLINUZ, &vmlinuz)?;

    // The initramfs ships inside the image rootfs (init-system builds); read it
    // back so the projector can copy it onto the ESP. Appliance builds omit the
    // label and boot directly.
    let initrd_bytes;
    let initrd_name;
    let initrd = match labels.get(label::INITRAMFS) {
        Some(path) => {
            initrd_bytes = std::fs::read(rootfs_subpath(rootfs.path(), label::INITRAMFS, path)?)?;
            initrd_name = Path::new(path).file_name().map_or_else(
                || "initramfs.img".to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            // Same guard as vmlinuz: this basename goes into `initrd /<name>`.
            reject_control_chars(label::INITRAMFS, &initrd_name)?;
            Some((initrd_bytes.as_slice(), initrd_name.as_str()))
        }
        None => None,
    };

    let architecture =
        Architecture::from_arch_str(&config.architecture).unwrap_or_else(Architecture::host);

    // Resolve the bootloader binary per the image's flavor.
    let bootloader_efi_bytes;
    let bootloader_efi = match flavor {
        "uki" => None,
        "systemd-boot" => {
            bootloader_efi_bytes =
                resolve_bootloader(architecture, bootloader_override, rootfs.path())?;
            Some(bootloader_efi_bytes.as_slice())
        }
        other => return Err(CompileError::UnsupportedBootloader(other.to_string())),
    };

    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    info!(
        reference,
        out = %out.display(),
        flavor,
        entrypoint,
        "compiling bootable image to disk"
    );
    let projection = project_disk(
        out,
        &DiskInputs {
            geometry,
            rootfs_dir: rootfs.path(),
            vmlinuz: &vmlinuz,
            kernel_release,
            bootloader_efi,
            initrd,
            architecture,
            extra_cmdline,
        },
    )?;

    Ok(CompileReport {
        source_digest: entry.digest,
        projection,
        entrypoint: entrypoint.to_string(),
        flavor: flavor.to_string(),
    })
}

fn require_label<'a>(
    labels: &'a BTreeMap<String, String>,
    key: &'static str,
) -> Result<&'a str, CompileError> {
    labels
        .get(key)
        .map(String::as_str)
        .ok_or(CompileError::MissingLabel(key))
}

/// Resolve a boot-manifest *path* label (`kernel.vmlinuz` / `initramfs`) to a
/// file **inside** the materialized rootfs, refusing any escape. The value is
/// attacker-controlled (it comes from a pulled image), so this is the
/// containment boundary that stops a malicious image from making the projector
/// read a host file onto the disk it produces:
///
/// 1. Reject non-`Normal` path components (`..`, absolute / prefix) — blocks the
///    `../../etc/shadow` traversal.
/// 2. Canonicalize the result and require it stays under the (canonicalized)
///    rootfs — blocks a layer that planted a symlink whose target points out,
///    and incidentally rejects a label naming a file the image doesn't contain.
fn rootfs_subpath(
    rootfs: &Path,
    label: &'static str,
    value: &str,
) -> Result<PathBuf, CompileError> {
    let unsafe_path = || CompileError::UnsafeLabelPath {
        label,
        value: value.to_string(),
    };

    let mut candidate = rootfs.to_path_buf();
    for comp in Path::new(value.trim_start_matches('/')).components() {
        match comp {
            std::path::Component::Normal(c) => candidate.push(c),
            std::path::Component::CurDir => {}
            _ => return Err(unsafe_path()),
        }
    }

    // `canonicalize` resolves symlinks (and requires the target to exist), so a
    // planted symlink pointing outside the rootfs canonicalizes outside it.
    let canonical = candidate.canonicalize().map_err(|_| unsafe_path())?;
    let root_canonical = rootfs.canonicalize().map_err(CompileError::Io)?;
    if !canonical.starts_with(&root_canonical) {
        return Err(unsafe_path());
    }
    Ok(canonical)
}

/// Reject a boot-manifest value that gets interpolated into the loader
/// entry / UKI cmdline if it carries a control character (newline, CR, …) —
/// otherwise a crafted value could inject extra bootloader directives.
fn reject_control_chars(label: &'static str, value: &str) -> Result<(), CompileError> {
    if value.chars().any(char::is_control) {
        return Err(CompileError::UnsafeLabelValue { label });
    }
    Ok(())
}

/// [`reject_control_chars`] applied to a resolved path's *basename* — the
/// kernel/initramfs filenames are interpolated into the loader entry
/// (`linux /<name>`, `initrd /<name>`). `rootfs_subpath` confines the path
/// inside the rootfs but says nothing about the filename's character set.
fn reject_filename_control_chars(label: &'static str, path: &Path) -> Result<(), CompileError> {
    if let Some(name) = path.file_name() {
        reject_control_chars(label, &name.to_string_lossy())?;
    }
    Ok(())
}

/// Resolve the systemd-boot `.efi`, in precedence order:
///
/// 1. the explicit `bootloader_override` argument (a library test seam; there
///    is no CLI flag for it);
/// 2. a bootloader shipped *inside the image rootfs*
///    (`/usr/lib/systemd/boot/efi/<arch>.efi`, e.g. from the userland's own
///    `systemd-boot` package), confined to the rootfs via [`rootfs_subpath`] so
///    a planted symlink can't read a host file out onto the disk.
///
/// There is **no host fallback**: the disk must be reproducible from the image
/// alone, so a classic-flavor image that ships no bootloader is an error (use
/// `flavor=uki`, or install systemd-boot into the rootfs).
fn resolve_bootloader(
    architecture: Architecture,
    override_path: Option<&Path>,
    rootfs: &Path,
) -> Result<Vec<u8>, CompileError> {
    // 1. Explicit override wins.
    if let Some(p) = override_path {
        return std::fs::read(p).map_err(|_| CompileError::BootloaderUnavailable {
            kind: "systemd-boot".to_string(),
            tried: p.display().to_string(),
        });
    }

    let filename = architecture.systemd_boot_filename();
    let in_image_rel = format!("usr/lib/systemd/boot/efi/{filename}");

    // 2. A bootloader the rootfs provides. `rootfs_subpath` canonicalizes and
    //    confines the result inside the rootfs, so a symlink escaping to a host
    //    file (or an absent path) is refused. There is no host fallback: the
    //    disk must be reproducible from the image alone.
    if let Ok(p) = rootfs_subpath(rootfs, "in-image bootloader", &in_image_rel)
        && let Ok(bytes) = std::fs::read(&p)
    {
        return Ok(bytes);
    }

    Err(CompileError::BootloaderUnavailable {
        kind: "systemd-boot".to_string(),
        tried: format!("{in_image_rel} (in image)"),
    })
}

// ── Minimal OCI manifest / config shapes (label + layer extraction only) ─────

#[derive(Debug, Default, Deserialize)]
struct Manifest {
    #[serde(rename = "mediaType", default)]
    media_type: String,
    #[serde(default)]
    config: Descriptor,
    #[serde(default)]
    layers: Vec<Descriptor>,
}

impl Manifest {
    fn is_index(&self) -> bool {
        self.media_type.contains("image.index") || self.media_type.contains("manifest.list")
    }
}

#[derive(Debug, Default, Deserialize)]
struct Descriptor {
    #[serde(default)]
    digest: String,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigDoc {
    #[serde(default)]
    architecture: String,
    #[serde(default)]
    config: ConfigSection,
}

#[derive(Debug, Default, Deserialize)]
struct ConfigSection {
    #[serde(default, rename = "Labels")]
    labels: BTreeMap<String, String>,
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::partition::PartitionView;
    use fatfs::{FileSystem, FsOptions};
    use std::fs::OpenOptions;
    use std::io::Read;
    use tempfile::tempdir;
    use umf_oci::image::{ContainerConfig, ImageConfig, LayerSource, emit_image};

    fn fake_efi() -> Vec<u8> {
        let mut b = vec![b'M', b'Z', 0x90, 0x00];
        b.extend_from_slice(&[0u8; 252]);
        b
    }

    fn small_geometry() -> DiskGeometry {
        DiskGeometry {
            disk_size_bytes: 256 * 1024 * 1024,
            esp_size_bytes: 64 * 1024 * 1024,
        }
    }

    /// Emit a bootable-OS image into `layout`: a rootfs layer carrying
    /// `boot/vmlinuz-<rel>` plus the `type=bootable` boot manifest.
    fn emit_bootable(layout: &ImageLayout, reference: &str, release: &str) {
        let rootfs = tempdir().expect("rootfs dir");
        let boot = rootfs.path().join("boot");
        std::fs::create_dir_all(&boot).unwrap();
        std::fs::write(
            boot.join(format!("vmlinuz-{release}")),
            b"fake-kernel-image",
        )
        .unwrap();

        let mut labels = BTreeMap::new();
        labels.insert(label::TYPE.to_string(), "bootable".to_string());
        labels.insert(label::ENTRYPOINT.to_string(), "appliance".to_string());
        labels.insert(label::KERNEL_RELEASE.to_string(), release.to_string());
        labels.insert(
            label::KERNEL_VMLINUZ.to_string(),
            format!("/boot/vmlinuz-{release}"),
        );
        labels.insert(label::KERNEL_CMDLINE.to_string(), "init=/myapp".to_string());
        labels.insert(label::ROOTFS_FS.to_string(), "squashfs".to_string());
        labels.insert(label::FLAVOR.to_string(), "systemd-boot".to_string());

        let layer = LayerSource::from_directory(rootfs.path()).expect("layer");
        let config = ImageConfig {
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            umf_type: L0Kind::Bootable,
            container: ContainerConfig {
                labels,
                ..ContainerConfig::default()
            },
            ..ImageConfig::default()
        };
        emit_image(layout, &[layer], &config, reference).expect("emit");
    }

    #[test]
    fn compile_image_projects_a_bootable_disk() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/bootable:test";
        emit_bootable(&layout, reference, "7.0");

        let efi = dir.path().join("fake.efi");
        std::fs::write(&efi, fake_efi()).unwrap();
        let out = dir.path().join("disk.img");

        let report =
            compile_image(&layout, reference, &out, small_geometry(), Some(&efi)).expect("compile");

        assert_eq!(report.flavor, "systemd-boot");
        assert_eq!(report.entrypoint, "appliance");
        assert!(!report.source_digest.is_empty());

        let bytes = std::fs::read(&out).expect("read disk");
        assert_eq!(&bytes[510..512], &[0x55, 0xAA], "protective MBR missing");
        assert_eq!(&bytes[512..520], b"EFI PART", "GPT signature missing");

        // The kernel landed on the ESP.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&out)
            .expect("reopen");
        let view = PartitionView::new(
            file,
            report.projection.esp_start_bytes,
            report.projection.esp_size_bytes,
            "ESP",
        );
        let fs = FileSystem::new(view, FsOptions::new()).expect("mount esp");
        let mut vmlinuz = fs
            .root_dir()
            .open_file("vmlinuz-7.0")
            .expect("vmlinuz on ESP");
        let mut vbuf = Vec::new();
        vmlinuz.read_to_end(&mut vbuf).expect("read vmlinuz");
        assert_eq!(vbuf, b"fake-kernel-image");
    }

    #[test]
    fn resolve_bootloader_uses_in_image_bootloader() {
        // The classic bootloader is read from the rootfs when no override is
        // given (there is no host fallback — the image must ship its own).
        let rootfs = tempdir().expect("rootfs");
        let arch = Architecture::from_arch_str("amd64").expect("arch");
        let efi_dir = rootfs.path().join("usr/lib/systemd/boot/efi");
        std::fs::create_dir_all(&efi_dir).unwrap();
        std::fs::write(efi_dir.join(arch.systemd_boot_filename()), b"in-image-efi").unwrap();

        let bytes = resolve_bootloader(arch, None, rootfs.path()).expect("resolve");
        assert_eq!(bytes, b"in-image-efi");
    }

    #[test]
    fn resolve_bootloader_override_beats_in_image() {
        let rootfs = tempdir().expect("rootfs");
        let arch = Architecture::from_arch_str("amd64").expect("arch");
        let efi_dir = rootfs.path().join("usr/lib/systemd/boot/efi");
        std::fs::create_dir_all(&efi_dir).unwrap();
        std::fs::write(efi_dir.join(arch.systemd_boot_filename()), b"in-image-efi").unwrap();
        let override_efi = rootfs.path().join("override.efi");
        std::fs::write(&override_efi, b"override-efi").unwrap();

        let bytes = resolve_bootloader(arch, Some(&override_efi), rootfs.path()).expect("resolve");
        assert_eq!(bytes, b"override-efi");
    }

    #[test]
    fn resolve_bootloader_in_image_symlink_escape_is_not_followed() {
        // SECURITY: an in-image bootloader that's a symlink pointing outside the
        // rootfs must not be read (it could leak a host file onto the disk). It
        // is refused; with no host fallback, the resolve errors.
        let outside = tempdir().expect("outside");
        let secret = outside.path().join("host-secret.efi");
        std::fs::write(&secret, b"host-secret").unwrap();

        let rootfs = tempdir().expect("rootfs");
        let arch = Architecture::from_arch_str("amd64").expect("arch");
        let efi_dir = rootfs.path().join("usr/lib/systemd/boot/efi");
        std::fs::create_dir_all(&efi_dir).unwrap();
        std::os::unix::fs::symlink(&secret, efi_dir.join(arch.systemd_boot_filename())).unwrap();

        let result = resolve_bootloader(arch, None, rootfs.path());
        // The escaped secret is never returned; with no host fallback this is a
        // BootloaderUnavailable error.
        assert!(
            matches!(result, Err(CompileError::BootloaderUnavailable { .. })),
            "symlink escape must be refused (no host fallback): {result:?}"
        );
    }

    #[test]
    fn compile_image_rejects_non_bootable() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/container:test";

        let mut labels = BTreeMap::new();
        labels.insert(label::TYPE.to_string(), "container".to_string());
        let config = ImageConfig {
            umf_type: L0Kind::Container,
            container: ContainerConfig {
                labels,
                ..ContainerConfig::default()
            },
            ..ImageConfig::default()
        };
        emit_image(&layout, &[], &config, reference).expect("emit");

        let out = dir.path().join("disk.img");
        let err = compile_image(&layout, reference, &out, small_geometry(), None).unwrap_err();
        assert!(
            matches!(err, CompileError::NotBootable { .. }),
            "got {err:?}"
        );
    }

    #[test]
    fn compile_image_missing_reference_is_an_error() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let out = dir.path().join("disk.img");
        let err = compile_image(
            &layout,
            "example.invalid/absent:1",
            &out,
            small_geometry(),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, CompileError::Oci(_)), "got {err:?}");
    }

    /// Emit a `type=bootable` image into `layout` from `rootfs` (the test's own
    /// layer tree), plus the standard boot manifest with caller-supplied label
    /// overrides — lets a test inject a malicious value.
    fn seed_custom_image(
        layout: &ImageLayout,
        reference: &str,
        rootfs: &std::path::Path,
        overrides: &[(&str, &str)],
    ) {
        let mut labels = std::collections::BTreeMap::new();
        labels.insert(label::TYPE.to_string(), "bootable".to_string());
        labels.insert(label::ENTRYPOINT.to_string(), "appliance".to_string());
        labels.insert(label::KERNEL_RELEASE.to_string(), "7.0".to_string());
        labels.insert(
            label::KERNEL_VMLINUZ.to_string(),
            "/boot/vmlinuz-7.0".to_string(),
        );
        labels.insert(label::FLAVOR.to_string(), "systemd-boot".to_string());
        for (k, v) in overrides {
            labels.insert((*k).to_string(), (*v).to_string());
        }
        let layer = LayerSource::from_directory(rootfs).expect("layer");
        let config = ImageConfig {
            architecture: "amd64".to_string(),
            os: "linux".to_string(),
            umf_type: L0Kind::Bootable,
            container: ContainerConfig {
                labels,
                ..ContainerConfig::default()
            },
            ..ImageConfig::default()
        };
        emit_image(layout, &[layer], &config, reference).expect("emit");
    }

    /// `seed_custom_image` over a benign rootfs that carries a real
    /// `boot/vmlinuz-7.0`.
    fn emit_bootable_custom(layout: &ImageLayout, reference: &str, overrides: &[(&str, &str)]) {
        let rootfs = tempdir().expect("rootfs");
        std::fs::create_dir_all(rootfs.path().join("boot")).unwrap();
        std::fs::write(rootfs.path().join("boot/vmlinuz-7.0"), b"kernel").unwrap();
        seed_custom_image(layout, reference, rootfs.path(), overrides);
    }

    fn compile_to_tmp(
        layout: &ImageLayout,
        reference: &str,
        dir: &std::path::Path,
    ) -> Result<CompileReport, CompileError> {
        let efi = dir.join("fake.efi");
        std::fs::write(&efi, fake_efi()).unwrap();
        compile_image(
            layout,
            reference,
            &dir.join("disk.img"),
            small_geometry(),
            Some(&efi),
        )
    }

    /// SECURITY (regression for the confirmed exploit): a `kernel.vmlinuz` label
    /// that traverses out of the rootfs via `..` would otherwise copy a HOST
    /// file onto the ESP. It must be rejected, not followed.
    #[test]
    fn compile_image_rejects_vmlinuz_label_traversal() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/evil-traversal:1";
        emit_bootable_custom(
            &layout,
            reference,
            &[(
                label::KERNEL_VMLINUZ,
                "../../../../../../../../../../../../etc/hostname",
            )],
        );
        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            matches!(result, Err(CompileError::UnsafeLabelPath { .. })),
            "vmlinuz `..` traversal must be rejected, got {result:?}"
        );
    }

    /// SECURITY: the symlink route — a layer planting `boot/evil -> /etc/hostname`
    /// and a `kernel.vmlinuz` pointing at it (no `..`, so containment relies on
    /// canonicalization) — must also be rejected.
    #[test]
    fn compile_image_rejects_vmlinuz_symlink_escape() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/evil-symlink:1";

        let rootfs = tempdir().expect("rootfs");
        std::fs::create_dir_all(rootfs.path().join("boot")).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", rootfs.path().join("boot/evil")).unwrap();
        seed_custom_image(
            &layout,
            reference,
            rootfs.path(),
            &[(label::KERNEL_VMLINUZ, "/boot/evil")],
        );

        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            matches!(result, Err(CompileError::UnsafeLabelPath { .. })),
            "vmlinuz symlink escape must be rejected, got {result:?}"
        );
    }

    /// SECURITY: a `kernel.cmdline` carrying a newline would inject extra
    /// systemd-boot directives into the loader entry — must be rejected.
    #[test]
    fn compile_image_rejects_cmdline_control_chars() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/evil-cmdline:1";
        emit_bootable_custom(
            &layout,
            reference,
            &[(label::KERNEL_CMDLINE, "quiet\nlinux /EFI/BOOT/evil.efi")],
        );
        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            matches!(result, Err(CompileError::UnsafeLabelValue { .. })),
            "cmdline newline injection must be rejected, got {result:?}"
        );
    }

    /// The legitimate path still works: a well-formed `kernel.vmlinuz` inside the
    /// rootfs compiles fine (guards reject escapes, not normal use).
    #[test]
    fn compile_image_accepts_in_rootfs_vmlinuz() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/good:1";
        emit_bootable_custom(&layout, reference, &[]);
        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            result.is_ok(),
            "well-formed bootable image must compile, got {result:?}"
        );
    }

    /// Regression (#198): an image declaring a non-squashfs `rootfs.fs` must be
    /// rejected — the projector only writes squashfs, and silently compiling
    /// `ext4` to squashfs would misrepresent the on-disk filesystem.
    #[test]
    fn compile_image_rejects_non_squashfs_rootfs_fs() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/ext4-rootfs:1";
        emit_bootable_custom(&layout, reference, &[(label::ROOTFS_FS, "ext4")]);
        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            matches!(result, Err(CompileError::Io(_))),
            "non-squashfs rootfs.fs must be rejected, got {result:?}"
        );
    }

    /// The explicit `rootfs.fs=squashfs` label still compiles (the guard rejects
    /// only the unimplemented filesystems, not the supported one).
    #[test]
    fn compile_image_accepts_explicit_squashfs_rootfs_fs() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/squashfs-rootfs:1";
        emit_bootable_custom(&layout, reference, &[(label::ROOTFS_FS, "squashfs")]);
        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            result.is_ok(),
            "explicit squashfs rootfs.fs must compile, got {result:?}"
        );
    }

    /// SECURITY (regression for the boot-entry filename-injection finding): a
    /// `kernel.vmlinuz` pointing at a real file whose *name* carries a newline
    /// must be rejected. The basename is interpolated into `linux /<name>` in
    /// the loader entry, so a newline would inject an extra directive line
    /// (e.g. `options nokaslr`). `rootfs_subpath` contains the path but not the
    /// filename charset, so this is caught by the filename guard.
    #[test]
    fn compile_image_rejects_vmlinuz_filename_control_chars() {
        let dir = tempdir().expect("dir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let reference = "example.invalid/evil-filename:1";

        // A real file inside the rootfs whose name carries a newline (Linux
        // permits any byte but `/` and NUL in a filename).
        let rootfs = tempdir().expect("rootfs");
        std::fs::create_dir_all(rootfs.path().join("boot")).unwrap();
        let evil_name = "vmlinuz\noptions nokaslr";
        std::fs::write(rootfs.path().join("boot").join(evil_name), b"x").unwrap();
        seed_custom_image(
            &layout,
            reference,
            rootfs.path(),
            &[(label::KERNEL_VMLINUZ, "/boot/vmlinuz\noptions nokaslr")],
        );

        let result = compile_to_tmp(&layout, reference, dir.path());
        assert!(
            matches!(result, Err(CompileError::UnsafeLabelValue { .. })),
            "vmlinuz filename with a control char must be rejected, got {result:?}"
        );
    }
}
