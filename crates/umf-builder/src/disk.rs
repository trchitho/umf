//! VM target — sparse disk image emission with a GPT/ESP boot partition.
//!
//! Round 3, issue #15. Produces L0 of a UMF VM build: a sparse raw disk image
//! laid out as protective MBR + GPT primary + ESP (FAT32, 500 MiB per spec) +
//! GPT backup. The chosen `BOOTLOADER` is installed at the UEFI fallback path
//! `/EFI/BOOT/BOOTX64.EFI` plus a minimal `loader/loader.conf`.
//!
//! Pure-Rust pipeline — no host-side `sgdisk` / `mkfs.fat` / `mtools` are
//! required, only the running kernel's sparse-file support (the disk file is
//! allocated with [`std::fs::File::set_len`], and only blocks the builder
//! actually writes consume backing storage). The two heavy crates we lean on
//! are [`gpt`] for the partition table and [`fatfs`] for the FAT32 filesystem
//! inside the ESP.
//!
//! [`build_vm`] is the public entry. It validates the AST shape (FROM scratch +
//! FIRMWARE present), resolves the bootloader binary via
//! [`crate::resolver::resolve_bootloader`], and emits the disk to the path
//! the caller supplies. Higher-level concerns — multi-stage VM builds, KERNEL +
//! INITRD installation, RUN micro-VM execution — are out of scope here; they
//! land in subsequent Round 3 issues (#16, #17, #18).

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions};
use gpt::mbr::ProtectiveMBR;
use gpt::{GptConfig, partition_types};
use thiserror::Error;
use tracing::{debug, info};
use umf_core::ast::{
    Ast, BootloaderKind, Directive, FirmwareKind, FromSource, KernelSource, RootfsSource, Stage,
};

use crate::kernel::{KernelInstallError, KernelLayout, install_into_staging};
use crate::registry::{ImageLayout, RegistryClient};
use crate::resolver::{
    BootloaderArtifact, BootloaderResolveError, KernelProvenance, KernelResolveError,
    RootfsProvenance, RootfsResolveError, resolve_bootloader, resolve_kernel, resolve_rootfs,
};
use crate::staging::{BuildStaging, StagingError};

// ── Constants ───────────────────────────────────────────────────────────────

/// Logical block size used for the produced disk. The whole pipeline assumes
/// 512-byte sectors; OVMF + every common hypervisor handles this fine and
/// there is no benefit on a VM build to using 4 K logical sectors at L0.
pub const LOGICAL_BLOCK_SIZE: u64 = 512;

/// Default size of the EFI System Partition. The spec mandates 500 MiB
/// (`docs/specification.md` FIRMWARE section). Override via
/// [`DiskBuildOptions::esp_size_bytes`].
pub const DEFAULT_ESP_SIZE_BYTES: u64 = 500 * 1024 * 1024;

/// Default overall disk image size. ESP (500 MiB) + a 12 MiB cushion for
/// the protective MBR, the GPT primary table, the GPT backup table, and any
/// non-ESP partitions a follow-up issue (#16 / #17) may carve out. Override
/// via [`DiskBuildOptions::disk_size_bytes`].
pub const DEFAULT_DISK_SIZE_BYTES: u64 = 512 * 1024 * 1024;

/// Reserved sectors per GPT header + partition table (in 512-byte LBAs).
/// The on-disk GPT spec uses LBA 0 for the protective MBR, LBA 1 for the
/// primary header, LBA 2..=33 for the primary entry array, and the same
/// shape mirrored at end-of-disk for the backup. 34 LBAs ≈ 17 KiB per side.
const GPT_RESERVED_LBA: u64 = 34;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by the VM disk builder.
#[derive(Debug, Error)]
pub enum DiskBuildError {
    /// AST has zero stages — degenerate input. The parser doesn't produce
    /// this, but a directly-constructed AST might.
    #[error("empty AST: no stages to build")]
    EmptyAst,

    /// The VM target only supports single-stage builds in this release.
    /// Multi-stage VM builds (where one stage's output is consumed by the
    /// next via `ADD --from=`) are deferred — once they land, this check
    /// relaxes to "the final stage is a `FROM scratch` boot-chain stage".
    #[error(
        "VM target currently supports single-stage builds only (got {0} stages); \
         multi-stage VM support lands in a follow-up"
    )]
    MultiStageNotSupported(usize),

    /// The single stage doesn't `FROM scratch`. The VM target needs a blank
    /// L0 so the full boot chain is unlocked.
    #[error("VM target requires `FROM scratch` (got `FROM {0}`)")]
    NotScratch(String),

    /// FIRMWARE directive is required for the VM target. The spec leaves it
    /// optional with an implied `uefi` default; the builder asks for it
    /// explicitly so the boot chain is visible in the source.
    #[error("FIRMWARE is required for the VM target (only `uefi` and `uefi-secure` accepted)")]
    MissingFirmware,

    /// `FIRMWARE uefi-secure` was declared but Secure Boot key delivery is
    /// not implemented yet (deferred per issue #15 acceptance).
    #[error("FIRMWARE uefi-secure: Secure Boot key delivery is deferred (issue #15 follow-up)")]
    SecureBootNotImplemented,

    /// BOOTLOADER kind isn't implemented in this release. Issue #15 ships
    /// `systemd-boot` and `none`; `grub` and any future kinds land later.
    #[error("BOOTLOADER {0} is not implemented in this release")]
    UnsupportedBootloader(&'static str),

    /// A non-boot-chain directive that isn't yet wired into the VM target
    /// was encountered. ROOTFS / KERNEL / INITRD / RUN / ENTRYPOINT and
    /// friends land in subsequent Round 3 issues; this error makes the
    /// staging visible rather than silently dropping the directive.
    #[error("{directive} is not wired into the VM target yet ({hint})")]
    DirectiveNotWired {
        /// The directive name that was rejected.
        directive: &'static str,
        /// Which follow-up issue will land it.
        hint: &'static str,
    },

    /// The configured disk size can't hold the ESP plus GPT overhead.
    #[error("disk size {disk} bytes too small; need at least {required} bytes for the ESP + GPT")]
    DiskTooSmall {
        /// Requested size.
        disk: u64,
        /// Minimum needed.
        required: u64,
    },

    /// Bootloader resolution failed (registry, cache, and host fallbacks all
    /// missed).
    #[error("bootloader resolution: {0}")]
    Resolve(#[from] BootloaderResolveError),

    /// Rootfs resolution failed (registry, cache, and upstream-fetch all
    /// missed, or the resolved tarball couldn't be unpacked).
    #[error("rootfs resolution: {0}")]
    RootfsResolve(#[from] RootfsResolveError),

    /// Kernel resolution failed (registry, cache, and override all
    /// missed; upstream-fetch deferred to a follow-up).
    #[error("kernel resolution: {0}")]
    KernelResolve(#[from] KernelResolveError),

    /// Kernel artifact unpacked but didn't carry the expected
    /// `boot/vmlinuz-*` or `lib/modules/<release>/` layout.
    #[error("kernel install: {0}")]
    KernelInstall(#[from] KernelInstallError),

    /// Staging error (tempdir creation, tar unpack, …).
    #[error("staging: {0}")]
    Staging(#[from] StagingError),

    /// Underlying GPT-write error from the `gpt` crate.
    #[error("GPT: {0}")]
    Gpt(#[from] gpt::GptError),

    /// Underlying protective-MBR-write error from the `gpt` crate.
    #[error("protective MBR: {0}")]
    Mbr(#[from] gpt::mbr::MBRError),

    /// I/O error from the disk-file or FAT-filesystem layer.
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
}

// ── Options + result ────────────────────────────────────────────────────────

/// Configuration for [`build_vm`].
///
/// Defaults to: 512 MiB total disk, 500 MiB ESP (matching the spec), and the
/// default `BOOTLOADER` resolution chain (registry → cache → host). Pass
/// `&DiskBuildOptions::default()` for the conventional VM build.
#[derive(Debug, Clone)]
pub struct DiskBuildOptions {
    /// Total size of the produced disk image, in bytes. Default
    /// [`DEFAULT_DISK_SIZE_BYTES`] (512 MiB).
    pub disk_size_bytes: u64,
    /// Size of the EFI System Partition, in bytes. Default
    /// [`DEFAULT_ESP_SIZE_BYTES`] (500 MiB, per spec).
    pub esp_size_bytes: u64,
    /// Explicit path to a `systemd-bootx64.efi` (or equivalent) binary on the
    /// host. When set, this short-circuits the resolver — useful for tests
    /// and for sovereign builds where the operator already curates the
    /// bootloader binary outside any registry.
    pub bootloader_path_override: Option<PathBuf>,
    /// Registry reference to try when resolving the bootloader, e.g.
    /// `"ghcr.io/imagilux/systemd-boot:latest"`. `None` skips the registry
    /// step of the chain.
    pub bootloader_registry_ref: Option<String>,
    /// Explicit path to a rootfs tarball (gzipped or plain) on the host.
    /// Short-circuits the ROOTFS resolver chain — primarily used by tests
    /// and air-gapped builds with curated tarballs.
    pub rootfs_path_override: Option<PathBuf>,
    /// Registry reference to try when resolving the rootfs, e.g.
    /// `"ghcr.io/imagilux/rootfs-alpine:3.21.0"`. `None` skips the registry
    /// step of the chain (cache + upstream still run).
    pub rootfs_registry_ref: Option<String>,
    /// Explicit path to a kernel tarball (gzipped or plain). The tarball
    /// is expected to expose `boot/vmlinuz-<release>` and
    /// `lib/modules/<release>/`. Short-circuits the KERNEL resolver chain.
    pub kernel_path_override: Option<PathBuf>,
    /// Registry reference to try when resolving the kernel, e.g.
    /// `"ghcr.io/imagilux/kernel-linux:6.6.79"`. `None` skips the registry
    /// step (cache + override still work).
    pub kernel_registry_ref: Option<String>,
    /// When `Some`, the unpacked rootfs staging directory is persisted at
    /// the given path after the build finishes (otherwise it's dropped
    /// with the tempdir). Useful for inspection and for follow-up phases
    /// of the build that consume the staging tree. Until #17 the on-disk
    /// ROOTFS partition isn't written, so this is the only way to see
    /// what L1+ would look like.
    pub staging_keep_path: Option<PathBuf>,
}

impl Default for DiskBuildOptions {
    fn default() -> Self {
        Self {
            disk_size_bytes: DEFAULT_DISK_SIZE_BYTES,
            esp_size_bytes: DEFAULT_ESP_SIZE_BYTES,
            bootloader_path_override: None,
            bootloader_registry_ref: None,
            rootfs_path_override: None,
            rootfs_registry_ref: None,
            kernel_path_override: None,
            kernel_registry_ref: None,
            staging_keep_path: None,
        }
    }
}

/// Description of a successfully built VM disk image.
#[derive(Debug, Clone)]
pub struct DiskBuildOutput {
    /// Filesystem path the disk was written to.
    pub disk_path: PathBuf,
    /// Total logical size of the disk in bytes (`disk_size_bytes` from the
    /// options). The on-disk footprint is sparser — only blocks actually
    /// written consume backing storage.
    pub disk_size_bytes: u64,
    /// First byte of the ESP within the disk file.
    pub esp_start_bytes: u64,
    /// Length of the ESP in bytes.
    pub esp_size_bytes: u64,
    /// Selected firmware kind (echo of the FIRMWARE directive).
    pub firmware: FirmwareKind,
    /// Selected bootloader kind (echo of the BOOTLOADER directive, or the
    /// directive's default when absent).
    pub bootloader: BootloaderKind,
    /// Where the bootloader binary came from (`None` when
    /// `BOOTLOADER none`).
    pub bootloader_source: Option<crate::resolver::BootloaderSource>,
    /// Where the rootfs tarball came from (`None` when ROOTFS was absent
    /// or `ROOTFS none`).
    pub rootfs_source: Option<RootfsProvenance>,
    /// Where the kernel artifact came from (`None` when KERNEL was absent
    /// or `KERNEL none`).
    pub kernel_source: Option<KernelProvenance>,
    /// Kernel layout in staging — release identifier + on-disk paths for
    /// `vmlinuz` and the modules tree, set when a kernel was installed.
    /// Consumers (INITRD generator #50, ESP populator #17) read this to
    /// find what to ship onward.
    pub kernel_layout: Option<KernelLayout>,
    /// Filesystem path the unpacked rootfs staging tree was persisted at,
    /// when [`DiskBuildOptions::staging_keep_path`] was set. `None` means
    /// the staging was dropped at the end of the build (default behaviour).
    pub staging_path: Option<PathBuf>,
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Build the VM target — emit a sparse, bootable raw disk image at
/// `disk_path`.
///
/// `layout` is the on-disk OCI image-layout cache (used by the bootloader
/// resolver to look up an already-pulled bootloader artifact, and as the
/// destination for any registry pull triggered by resolution). `registry` is
/// optional — when present, the resolver may try to pull a bootloader
/// artifact from a remote registry; when `None`, only the cache and host
/// fallbacks are consulted.
///
/// On success the disk file at `disk_path` is overwritten with a new sparse
/// image of the configured size; a [`DiskBuildOutput`] describes the layout.
pub async fn build_vm(
    ast: &Ast,
    layout: &ImageLayout,
    registry: Option<&RegistryClient>,
    disk_path: &Path,
    options: &DiskBuildOptions,
) -> Result<DiskBuildOutput, DiskBuildError> {
    let stage = validate_ast_for_vm(ast)?;
    let firmware = require_firmware(stage)?;
    let bootloader = pick_bootloader(stage);
    let rootfs_directive = pick_rootfs(stage);
    let kernel_directive = pick_kernel(stage);
    check_unwired_directives(stage)?;

    if firmware == FirmwareKind::UefiSecure {
        return Err(DiskBuildError::SecureBootNotImplemented);
    }

    let plan = compute_disk_plan(options)?;
    info!(
        disk = %disk_path.display(),
        disk_size = plan.disk_size_bytes,
        esp_size = plan.esp_size_bytes,
        firmware = ?firmware,
        bootloader = ?bootloader,
        "building VM disk image",
    );

    // Reject unsupported kinds before touching the resolver — saves a
    // network round-trip on `BOOTLOADER grub` while it's not implemented.
    if matches!(bootloader, BootloaderKind::Grub) {
        return Err(DiskBuildError::UnsupportedBootloader("grub"));
    }

    let resolved = match &bootloader {
        BootloaderKind::None => None,
        kind => Some(
            resolve_bootloader(
                kind.clone(),
                registry,
                layout,
                options.bootloader_path_override.as_deref(),
                options.bootloader_registry_ref.as_deref(),
            )
            .await?,
        ),
    };

    // ROOTFS + KERNEL: resolve + unpack into a shared staging. ROOTFS first
    // (L1), KERNEL second (L2) — KERNEL's `boot/vmlinuz-*` and
    // `lib/modules/<release>/` layer on top of L1's filesystem tree. The
    // staging is always allocated (cheap: a single `mkdtemp`) but only
    // populated when one of the L1+ directives is present; the empty case
    // is dropped at the end without writing anywhere.
    let mut staging = BuildStaging::new()?;
    let needs_staging = rootfs_directive.is_some() || kernel_directive.is_some();

    let rootfs_source = if let Some(reference) = rootfs_directive {
        let art = resolve_rootfs(
            reference,
            registry,
            layout,
            options.rootfs_path_override.as_deref(),
            options.rootfs_registry_ref.as_deref(),
        )
        .await?;
        staging.unpack_tarball(&art.tarball_path)?;
        Some(art.provenance.clone())
    } else {
        None
    };

    let (kernel_source, kernel_layout) = if let Some(reference) = kernel_directive {
        let art = resolve_kernel(
            reference,
            registry,
            layout,
            options.kernel_path_override.as_deref(),
            options.kernel_registry_ref.as_deref(),
        )
        .await?;
        let layout_out = install_into_staging(&art, &mut staging)?;
        (Some(art.provenance.clone()), Some(layout_out))
    } else {
        (None, None)
    };

    let staging_path = match (&options.staging_keep_path, needs_staging) {
        (Some(target), true) => Some(persist_staging(staging, target)?),
        _ => None,
    };

    let (esp_first_lba, esp_size_lba) = write_gpt(disk_path, &plan)?;

    if let Some(artifact) = resolved.as_ref() {
        install_systemd_boot(
            disk_path,
            esp_first_lba * LOGICAL_BLOCK_SIZE,
            esp_size_lba * LOGICAL_BLOCK_SIZE,
            artifact,
        )?;
    } else {
        // BOOTLOADER none: ESP is created and formatted FAT32 but left empty.
        format_empty_esp(
            disk_path,
            esp_first_lba * LOGICAL_BLOCK_SIZE,
            esp_size_lba * LOGICAL_BLOCK_SIZE,
        )?;
    }

    Ok(DiskBuildOutput {
        disk_path: disk_path.to_path_buf(),
        disk_size_bytes: plan.disk_size_bytes,
        esp_start_bytes: esp_first_lba * LOGICAL_BLOCK_SIZE,
        esp_size_bytes: esp_size_lba * LOGICAL_BLOCK_SIZE,
        firmware,
        bootloader,
        bootloader_source: resolved.map(|a| a.source),
        rootfs_source,
        kernel_source,
        kernel_layout,
        staging_path,
    })
}

/// Persist a staging tree at the path the caller supplied: detach the
/// tempdir from auto-cleanup and rename (or copy) its content into place.
fn persist_staging(staging: BuildStaging, target: &Path) -> Result<PathBuf, DiskBuildError> {
    if target.exists() {
        std::fs::remove_dir_all(target)?;
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let detached = staging.into_path();
    // rename is fine within a filesystem; fall back to a recursive copy when
    // it crosses filesystem boundaries (e.g. tempdir on tmpfs, target on
    // ext4).
    if let Err(err) = std::fs::rename(&detached, target) {
        if err.raw_os_error() == Some(libc_exdev_compat()) {
            copy_dir_recursive(&detached, target)?;
            std::fs::remove_dir_all(&detached)?;
        } else {
            return Err(DiskBuildError::Io(err));
        }
    }
    Ok(target.to_path_buf())
}

const fn libc_exdev_compat() -> i32 {
    // `EXDEV` — cross-device rename. Linux uses 18, but this is also the value
    // on every other Unix we care about. Hard-coded so we don't pull in the
    // libc crate just for one constant.
    18
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if kind.is_dir() {
            copy_dir_recursive(&src_path, &dst_path)?;
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&src_path)?;
            std::os::unix::fs::symlink(target, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

// ── AST validation ──────────────────────────────────────────────────────────

fn validate_ast_for_vm(ast: &Ast) -> Result<&Stage, DiskBuildError> {
    if ast.stages.is_empty() {
        return Err(DiskBuildError::EmptyAst);
    }
    if ast.stages.len() > 1 {
        return Err(DiskBuildError::MultiStageNotSupported(ast.stages.len()));
    }
    let stage = &ast.stages[0];
    match &stage.from.source {
        FromSource::Scratch => Ok(stage),
        FromSource::Reference(s) => Err(DiskBuildError::NotScratch(s.value.clone())),
    }
}

fn require_firmware(stage: &Stage) -> Result<FirmwareKind, DiskBuildError> {
    for directive in &stage.directives {
        if let Directive::Firmware(f) = directive {
            return Ok(f.kind);
        }
    }
    Err(DiskBuildError::MissingFirmware)
}

fn pick_bootloader(stage: &Stage) -> BootloaderKind {
    for directive in &stage.directives {
        if let Directive::Bootloader(b) = directive {
            return b.kind.clone();
        }
    }
    // Spec default — see specification.md BOOTLOADER section.
    BootloaderKind::SystemdBoot
}

/// Pull the `ROOTFS <distribution>:<release>` directive out of the stage.
///
/// Returns `Some(reference)` for `ROOTFS <ref>`, and `None` for either an
/// absent directive or the explicit `ROOTFS none` value (both mean "no L1
/// userland", e.g. unikernel builds).
fn pick_rootfs(stage: &Stage) -> Option<&str> {
    for directive in &stage.directives {
        if let Directive::Rootfs(r) = directive {
            return match &r.source {
                RootfsSource::Reference(spanned) => Some(spanned.value.as_str()),
                RootfsSource::None => None,
            };
        }
    }
    None
}

/// Pull the `KERNEL <source>:<release>` directive out of the stage.
///
/// Returns `Some(reference)` for `KERNEL <ref>`, and `None` for either an
/// absent directive or the explicit `KERNEL none` value (both mean "no L2
/// kernel layer", which is legal for container-shaped builds but not for
/// the VM target — `build_vm` doesn't fail on `KERNEL none` directly, but
/// any downstream consumer expecting a kernel will).
fn pick_kernel(stage: &Stage) -> Option<&str> {
    for directive in &stage.directives {
        if let Directive::Kernel(k) = directive {
            return match &k.source {
                KernelSource::Reference(spanned) => Some(spanned.value.as_str()),
                KernelSource::None => None,
            };
        }
    }
    None
}

fn check_unwired_directives(stage: &Stage) -> Result<(), DiskBuildError> {
    for directive in &stage.directives {
        match directive {
            // Already handled or harmless metadata.
            Directive::Firmware(_)
            | Directive::Bootloader(_)
            | Directive::Rootfs(_)
            | Directive::Kernel(_)
            | Directive::Label(_)
            | Directive::Env(_)
            | Directive::Arg(_) => {}

            // Boot-chain directives this PR doesn't wire — slated for #50/#17.
            Directive::Initrd(_) => {
                return Err(DiskBuildError::DirectiveNotWired {
                    directive: "INITRD",
                    hint: "lands with INITRD generation in #50",
                });
            }

            // Build-step / runtime-config directives — wired in #18 (RUN
            // micro-VM backend) and #19 (runtime config).
            Directive::Run(_)
            | Directive::Add(_)
            | Directive::Shell(_)
            | Directive::User(_)
            | Directive::Workdir(_)
            | Directive::Entrypoint(_)
            | Directive::Expose(_)
            | Directive::Enable(_)
            | Directive::Disable(_)
            | Directive::Hostname(_)
            | Directive::Locale(_)
            | Directive::Timezone(_) => {
                return Err(DiskBuildError::DirectiveNotWired {
                    directive: directive_name(directive),
                    hint: "lands with RUN micro-VM backend (#18) / runtime config (#19)",
                });
            }
        }
    }
    Ok(())
}

fn directive_name(d: &Directive) -> &'static str {
    match d {
        Directive::Label(_) => "LABEL",
        Directive::Env(_) => "ENV",
        Directive::Arg(_) => "ARG",
        Directive::Firmware(_) => "FIRMWARE",
        Directive::Bootloader(_) => "BOOTLOADER",
        Directive::Rootfs(_) => "ROOTFS",
        Directive::Kernel(_) => "KERNEL",
        Directive::Initrd(_) => "INITRD",
        Directive::Shell(_) => "SHELL",
        Directive::User(_) => "USER",
        Directive::Workdir(_) => "WORKDIR",
        Directive::Run(_) => "RUN",
        Directive::Add(_) => "ADD",
        Directive::Entrypoint(_) => "ENTRYPOINT",
        Directive::Expose(_) => "EXPOSE",
        Directive::Enable(_) => "ENABLE",
        Directive::Disable(_) => "DISABLE",
        Directive::Hostname(_) => "HOSTNAME",
        Directive::Locale(_) => "LOCALE",
        Directive::Timezone(_) => "TIMEZONE",
    }
}

// ── Disk plan ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct DiskPlan {
    disk_size_bytes: u64,
    esp_size_bytes: u64,
}

fn compute_disk_plan(options: &DiskBuildOptions) -> Result<DiskPlan, DiskBuildError> {
    let required = options.esp_size_bytes + 2 * GPT_RESERVED_LBA * LOGICAL_BLOCK_SIZE;
    if options.disk_size_bytes < required {
        return Err(DiskBuildError::DiskTooSmall {
            disk: options.disk_size_bytes,
            required,
        });
    }
    Ok(DiskPlan {
        disk_size_bytes: options.disk_size_bytes,
        esp_size_bytes: options.esp_size_bytes,
    })
}

// ── GPT emission ────────────────────────────────────────────────────────────

/// Create the disk file with the requested sparse length and lay down a
/// protective MBR (LBA 0), GPT primary header (LBA 1) + partition table
/// (LBA 2..=33), the ESP entry, and the GPT backup at the end-of-disk.
/// Returns the ESP's first LBA and length in LBAs as resolved by the `gpt`
/// crate's allocator.
fn write_gpt(disk_path: &Path, plan: &DiskPlan) -> Result<(u64, u64), DiskBuildError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(disk_path)?;
    file.set_len(plan.disk_size_bytes)?;

    // Protective MBR at LBA 0. Without this, every BIOS-aware tool — and most
    // UEFI firmware — refuses to recognise the disk as GPT. The PMBR spans
    // (total_lba - 1) sectors after itself, capped at u32::MAX.
    let total_lba = plan.disk_size_bytes / LOGICAL_BLOCK_SIZE;
    let mbr_size_lba = u32::try_from(total_lba.saturating_sub(1)).unwrap_or(u32::MAX);
    let mbr = ProtectiveMBR::with_lb_size(mbr_size_lba);
    mbr.overwrite_lba0(&mut file)?;

    // Hand the file to the gpt crate by value — `write()` returns it back.
    let mut disk = GptConfig::new()
        .writable(true)
        .change_partition_count(true)
        .create_from_device(file, None)?;

    let part_id = disk.add_partition("ESP", plan.esp_size_bytes, partition_types::EFI, 0, None)?;
    let part = disk
        .partitions()
        .get(&part_id)
        .ok_or_else(|| io::Error::other("gpt crate did not record the ESP it just added"))?
        .clone();
    let esp_first_lba = part.first_lba;
    let esp_size_lba = part.last_lba - part.first_lba + 1;
    debug!(
        first_lba = esp_first_lba,
        size_lba = esp_size_lba,
        "ESP placed by GPT allocator",
    );

    disk.write()?;
    Ok((esp_first_lba, esp_size_lba))
}

// ── ESP install ─────────────────────────────────────────────────────────────

fn install_systemd_boot(
    disk_path: &Path,
    esp_start_bytes: u64,
    esp_size_bytes: u64,
    artifact: &BootloaderArtifact,
) -> Result<(), DiskBuildError> {
    let file = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let view = PartitionView::new(file, esp_start_bytes, esp_size_bytes);
    format_then_populate_esp(view, Some(&artifact.bytes))?;
    Ok(())
}

fn format_empty_esp(
    disk_path: &Path,
    esp_start_bytes: u64,
    esp_size_bytes: u64,
) -> Result<(), DiskBuildError> {
    let file = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let view = PartitionView::new(file, esp_start_bytes, esp_size_bytes);
    format_then_populate_esp(view, None)?;
    Ok(())
}

fn format_then_populate_esp(
    mut view: PartitionView,
    bootloader: Option<&[u8]>,
) -> Result<(), DiskBuildError> {
    view.seek(SeekFrom::Start(0))?;
    fatfs::format_volume(
        &mut view,
        FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .volume_label(*b"UMF-ESP    "),
    )?;
    view.seek(SeekFrom::Start(0))?;

    let fs = FileSystem::new(view, FsOptions::new())?;
    if let Some(efi_bytes) = bootloader {
        let root = fs.root_dir();
        let efi = root.create_dir("EFI")?;
        let boot = efi.create_dir("BOOT")?;
        let mut bootx = boot.create_file("BOOTX64.EFI")?;
        bootx.write_all(efi_bytes)?;
        bootx.flush()?;
        drop(bootx);

        let loader_dir = root.create_dir("loader")?;
        let mut loader_conf = loader_dir.create_file("loader.conf")?;
        loader_conf.write_all(DEFAULT_LOADER_CONF.as_bytes())?;
        loader_conf.flush()?;
        drop(loader_conf);
    }
    fs.unmount()?;
    Ok(())
}

/// Default `loader/loader.conf` written into the ESP next to systemd-boot.
/// No boot entries are emitted in this release — the ESP is bootable but
/// systemd-boot will land on its "no entries found" prompt. Entries are
/// produced later, by KERNEL/INITRD/ENTRYPOINT in #16 / #19.
const DEFAULT_LOADER_CONF: &str = "\
# loader.conf — installed by UMF builder.
# Boot entries are written by KERNEL / ENTRYPOINT directives in later phases.
timeout 5
console-mode max
";

// ── PartitionView (Read + Write + Seek over an ESP slice of the disk) ───────

/// A windowed view of a disk file restricted to one partition.
///
/// Translates relative offsets into absolute file offsets so [`fatfs`] can
/// format and populate the partition while seeing the partition's start as
/// offset 0 and its length as the device size. The view owns the underlying
/// `File`; once dropped, the file handle is closed.
struct PartitionView {
    file: File,
    start_bytes: u64,
    length_bytes: u64,
    pos_bytes: u64,
}

impl PartitionView {
    fn new(file: File, start_bytes: u64, length_bytes: u64) -> Self {
        Self {
            file,
            start_bytes,
            length_bytes,
            pos_bytes: 0,
        }
    }

    fn remaining(&self) -> u64 {
        self.length_bytes.saturating_sub(self.pos_bytes)
    }
}

impl Read for PartitionView {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = self.remaining().min(buf.len() as u64) as usize;
        if max == 0 {
            return Ok(0);
        }
        self.file
            .seek(SeekFrom::Start(self.start_bytes + self.pos_bytes))?;
        let n = self.file.read(&mut buf[..max])?;
        self.pos_bytes += n as u64;
        Ok(n)
    }
}

impl Write for PartitionView {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let max = self.remaining().min(buf.len() as u64) as usize;
        if max == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "ESP partition full",
            ));
        }
        self.file
            .seek(SeekFrom::Start(self.start_bytes + self.pos_bytes))?;
        let n = self.file.write(&buf[..max])?;
        self.pos_bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for PartitionView {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(d) => self.length_bytes as i64 + d,
            SeekFrom::Current(d) => self.pos_bytes as i64 + d,
        };
        if new_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative seek in PartitionView",
            ));
        }
        self.pos_bytes = new_pos as u64;
        Ok(self.pos_bytes)
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;
    use umf_parser::parse;

    fn fake_efi_bytes() -> Vec<u8> {
        // Minimum prefix: PE/COFF "MZ" magic. Real systemd-boot binaries are
        // ~100 KiB; we only need a plausible header for the layout tests.
        let mut bytes = vec![b'M', b'Z', 0x90, 0x00];
        bytes.extend_from_slice(&[0u8; 252]); // pad to a typical DOS-header size
        bytes
    }

    fn write_fake_efi_to(path: &Path) -> std::io::Result<()> {
        fs::write(path, fake_efi_bytes())
    }

    fn options_with_override(dir: &Path) -> DiskBuildOptions {
        let efi = dir.join("fake.efi");
        write_fake_efi_to(&efi).expect("seed efi");
        DiskBuildOptions {
            bootloader_path_override: Some(efi),
            ..DiskBuildOptions::default()
        }
    }

    #[tokio::test]
    async fn rejects_non_scratch() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM debian:bookworm\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(&ast, &layout, None, &disk, &DiskBuildOptions::default())
            .await
            .unwrap_err();
        match err {
            DiskBuildError::NotScratch(s) => assert_eq!(s, "debian:bookworm"),
            other => panic!("expected NotScratch, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_missing_firmware() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM scratch\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_override(dir.path()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DiskBuildError::MissingFirmware));
    }

    #[tokio::test]
    async fn rejects_secure_boot_until_keys_implemented() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM scratch\nFIRMWARE uefi-secure\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_override(dir.path()),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DiskBuildError::SecureBootNotImplemented));
    }

    #[tokio::test]
    async fn rejects_grub_bootloader() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM scratch\nFIRMWARE uefi\nBOOTLOADER grub\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_override(dir.path()),
        )
        .await
        .unwrap_err();
        match err {
            DiskBuildError::UnsupportedBootloader(k) => assert_eq!(k, "grub"),
            other => panic!("expected UnsupportedBootloader, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_unwired_directive() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        // KERNEL is wired as of #16; INITRD still pending (#50). Use INITRD
        // as the marker that the unwired-directive guard still fires.
        let ast = parse("FROM scratch\nFIRMWARE uefi\nINITRD auto\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_override(dir.path()),
        )
        .await
        .unwrap_err();
        match err {
            DiskBuildError::DirectiveNotWired { directive, .. } => assert_eq!(directive, "INITRD"),
            other => panic!("expected DirectiveNotWired, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_disk_too_small() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM scratch\nFIRMWARE uefi\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).expect("seed");
        let opts = DiskBuildOptions {
            disk_size_bytes: 64 * 1024, // 64 KiB — smaller than the ESP below
            esp_size_bytes: 512 * 1024, // 512 KiB
            bootloader_path_override: Some(efi),
            ..DiskBuildOptions::default()
        };
        let err = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .unwrap_err();
        assert!(matches!(err, DiskBuildError::DiskTooSmall { .. }));
    }

    #[tokio::test]
    async fn builds_minimal_bootable_disk() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM scratch\nFIRMWARE uefi\nBOOTLOADER systemd-boot\n").expect("parse");
        let disk = dir.path().join("disk.img");

        let out = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_override(dir.path()),
        )
        .await
        .expect("build_vm");

        // GPT signature at LBA 1 of the disk.
        let bytes = fs::read(&disk).expect("read disk");
        assert_eq!(bytes.len(), DEFAULT_DISK_SIZE_BYTES as usize);
        let gpt_signature =
            &bytes[(LOGICAL_BLOCK_SIZE as usize)..(LOGICAL_BLOCK_SIZE as usize + 8)];
        assert_eq!(gpt_signature, b"EFI PART");

        // ESP region carries FAT32 magic ("FAT32   " at offset 0x52 of the
        // FAT32 boot sector).
        let esp_offset = out.esp_start_bytes as usize;
        let fat32_label = &bytes[esp_offset + 0x52..esp_offset + 0x5A];
        assert_eq!(fat32_label, b"FAT32   ");

        // /EFI/BOOT/BOOTX64.EFI is present and starts with the MZ prefix.
        // Re-open and walk via fatfs to make this read robust to any internal
        // layout choices fatfs makes.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .expect("reopen");
        let view = PartitionView::new(file, out.esp_start_bytes, out.esp_size_bytes);
        let fs = FileSystem::new(view, FsOptions::new()).expect("mount");
        let root = fs.root_dir();
        let efi = root.open_dir("EFI").expect("EFI dir");
        let boot = efi.open_dir("BOOT").expect("BOOT dir");
        let mut bootx = boot.open_file("BOOTX64.EFI").expect("BOOTX64.EFI");
        let mut buf = Vec::new();
        bootx.read_to_end(&mut buf).expect("read");
        assert_eq!(
            &buf[..2],
            b"MZ",
            "expected PE magic at start of BOOTX64.EFI"
        );
        // loader.conf is also present and non-empty.
        let loader_dir = root.open_dir("loader").expect("loader dir");
        let mut loader_conf = loader_dir.open_file("loader.conf").expect("loader.conf");
        let mut conf = String::new();
        // fatfs::File doesn't implement Read for &mut String directly — read
        // bytes first.
        let mut conf_bytes = Vec::new();
        loader_conf.read_to_end(&mut conf_bytes).expect("read conf");
        conf.push_str(std::str::from_utf8(&conf_bytes).expect("utf-8"));
        assert!(conf.contains("timeout"));
    }

    #[tokio::test]
    async fn rootfs_directive_resolves_and_unpacks_into_staging() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(
            "FROM scratch\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS alpine:3.21.0\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        // Synthetic rootfs tarball passed as the override — short-circuits
        // the resolver chain so the test runs offline.
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);
            let payload = b"NAME=\"Alpine Linux\"\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "etc/os-release", &payload[..])
                .expect("append");
            builder.finish().expect("finish");
        }
        let tarball = dir.path().join("synthetic-rootfs.tar");
        std::fs::write(&tarball, &tar_bytes).expect("seed tarball");

        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).expect("seed efi");

        let staging_keep = dir.path().join("kept-staging");
        let opts = DiskBuildOptions {
            bootloader_path_override: Some(efi),
            rootfs_path_override: Some(tarball.clone()),
            staging_keep_path: Some(staging_keep.clone()),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .expect("build_vm");

        // Provenance: override.
        match out.rootfs_source {
            Some(crate::resolver::RootfsProvenance::Override(p)) => assert_eq!(p, tarball),
            other => panic!("expected RootfsProvenance::Override, got {other:?}"),
        }
        // Staging tree persisted at the kept path.
        let kept = out.staging_path.expect("staging persisted");
        assert_eq!(kept, staging_keep);
        let os_release = kept.join("etc/os-release");
        assert!(os_release.is_file(), "missing /etc/os-release in staging");
        let content = std::fs::read_to_string(&os_release).expect("read");
        assert!(content.contains("Alpine"));
    }

    /// Build a kernel-shaped tarball for the disk-level tests.
    fn synthetic_kernel_tarball(release: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut bytes);
            builder.mode(tar::HeaderMode::Deterministic);

            let vmlinuz = b"fake-kernel-image";
            let mut h = tar::Header::new_gnu();
            h.set_size(vmlinuz.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            builder
                .append_data(&mut h, format!("boot/vmlinuz-{release}"), &vmlinuz[..])
                .unwrap();

            let module = b"fake-module";
            let mut h = tar::Header::new_gnu();
            h.set_size(module.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            builder
                .append_data(
                    &mut h,
                    format!("lib/modules/{release}/kernel/fs/ext4.ko"),
                    &module[..],
                )
                .unwrap();

            builder.finish().unwrap();
        }
        bytes
    }

    #[tokio::test]
    async fn kernel_directive_resolves_and_installs_into_staging() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(
            "FROM scratch\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS alpine:3.21.0\n\
             KERNEL linux:6.6.79\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        // ROOTFS-shaped tarball with /etc/os-release.
        let mut rootfs_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut rootfs_bytes);
            b.mode(tar::HeaderMode::Deterministic);
            let payload = b"NAME=\"Alpine Linux\"\n";
            let mut h = tar::Header::new_gnu();
            h.set_size(payload.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, "etc/os-release", &payload[..])
                .unwrap();
            b.finish().unwrap();
        }
        let rootfs_tarball = dir.path().join("rootfs.tar");
        std::fs::write(&rootfs_tarball, &rootfs_bytes).expect("seed rootfs");

        let kernel_tarball = dir.path().join("kernel.tar");
        std::fs::write(&kernel_tarball, synthetic_kernel_tarball("6.6.79")).expect("seed kernel");

        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).expect("seed efi");

        let staging_keep = dir.path().join("kept");
        let opts = DiskBuildOptions {
            bootloader_path_override: Some(efi),
            rootfs_path_override: Some(rootfs_tarball),
            kernel_path_override: Some(kernel_tarball),
            staging_keep_path: Some(staging_keep.clone()),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .expect("build_vm");

        match out.kernel_source {
            Some(crate::resolver::KernelProvenance::Override(_)) => {}
            other => panic!("expected KernelProvenance::Override, got {other:?}"),
        }
        let layout_out = out.kernel_layout.expect("kernel_layout present");
        assert_eq!(layout_out.release, "6.6.79");

        // Staging carries both rootfs and kernel contents layered.
        assert!(staging_keep.join("etc/os-release").is_file());
        assert!(staging_keep.join("boot/vmlinuz-6.6.79").is_file());
        assert!(
            staging_keep
                .join("lib/modules/6.6.79/kernel/fs/ext4.ko")
                .is_file(),
        );
    }

    #[tokio::test]
    async fn rootfs_none_skips_staging() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(
            "FROM scratch\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS none\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        let out = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_override(dir.path()),
        )
        .await
        .expect("build_vm");

        assert!(out.rootfs_source.is_none());
        assert!(out.staging_path.is_none());
    }

    #[tokio::test]
    async fn bootloader_none_leaves_esp_empty_but_formatted() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM scratch\nFIRMWARE uefi\nBOOTLOADER none\n").expect("parse");
        let disk = dir.path().join("disk.img");

        let opts = DiskBuildOptions::default();
        let out = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .expect("build_vm");

        // Disk built, ESP formatted, but EFI/BOOT does not exist.
        let bytes = fs::read(&disk).expect("read disk");
        let esp_offset = out.esp_start_bytes as usize;
        let fat32_label = &bytes[esp_offset + 0x52..esp_offset + 0x5A];
        assert_eq!(fat32_label, b"FAT32   ");

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .expect("reopen");
        let view = PartitionView::new(file, out.esp_start_bytes, out.esp_size_bytes);
        let fs = FileSystem::new(view, FsOptions::new()).expect("mount");
        let root = fs.root_dir();
        assert!(root.open_dir("EFI").is_err());
        assert!(out.bootloader_source.is_none());
    }

    #[test]
    fn partition_view_round_trips_within_bounds() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("dev.img");
        {
            let f = File::create(&path).expect("create");
            f.set_len(1024).expect("set_len");
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("reopen");
        let mut view = PartitionView::new(file, 256, 256);
        view.write_all(b"hello world").expect("write");
        view.seek(SeekFrom::Start(0)).expect("rewind");
        let mut buf = vec![0u8; 11];
        view.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"hello world");

        let raw = fs::read(&path).expect("read raw");
        assert_eq!(&raw[256..267], b"hello world");
        // Bytes outside the view's window remain zero.
        assert!(raw[..256].iter().all(|&b| b == 0));
    }

    #[test]
    fn partition_view_refuses_writes_past_end() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("dev.img");
        {
            let f = File::create(&path).expect("create");
            f.set_len(64).expect("set_len");
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("reopen");
        let mut view = PartitionView::new(file, 0, 16);
        view.write_all(b"sixteen-bytes!!!").expect("write 16");
        let err = view.write(b"X").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
    }
}
