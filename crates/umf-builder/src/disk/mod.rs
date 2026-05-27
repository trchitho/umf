//! VM target — sparse disk image emission with a GPT/ESP boot partition.
//!
//! Produces L0 of a UMF VM build: a sparse raw disk image laid out as
//! protective MBR + GPT primary + ESP (FAT32, 500 MiB per spec) + ROOTFS
//! partition (squashfs) + GPT backup. The chosen `BOOTLOADER` is installed
//! at the UEFI fallback path (`/EFI/BOOT/BOOTX64.EFI` on x86_64,
//! `/EFI/BOOT/BOOTAA64.EFI` on aarch64) plus a systemd-boot `loader.conf`
//! and entry referencing the staged kernel + (optional) initramfs.
//!
//! Pure-Rust pipeline — no host-side `sgdisk` / `mkfs.fat` / `mtools` are
//! required, only the running kernel's sparse-file support. The two heavy
//! crates we lean on are [`gpt`] for the partition table and [`fatfs`] for
//! the FAT32 filesystem inside the ESP.
//!
//! [`build_vm`] is the public entry. The AST shape it expects: a single
//! stage with `FIRMWARE` present and `FROM` resolving to a kernel artifact
//! (`org.imagilux.umf.type=kernel`). FROM is the kernel source — there is no
//! `KERNEL` directive. The initramfs is generated implicitly when
//! `ENTRYPOINT` selects an init system (`systemd` or `openrc`); binary-path
//! ENTRYPOINT (unikernel) skips it.

use std::io;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing::{debug, info};
use umf_core::architecture::Architecture;
use umf_core::ast::{Ast, BootloaderKind, EntrypointInit, FirmwareKind, FromSource};

use crate::filesystem::FilesystemError;
use crate::initrd::{InitrdError, InitrdReport, generate_initramfs};
use crate::kernel::{KernelLayout, KernelLayoutError, detect_kernel_layout};
use crate::resolver::{
    BootloaderResolveError, FromKernelProvenance, FromKernelResolveError, RootfsProvenance,
    RootfsResolveError, resolve_bootloader, resolve_from_kernel, resolve_rootfs,
};
use crate::runtime_config::{RuntimeConfigError, RuntimeConfigReport, apply_runtime_config};
use crate::vm_runner::RunStepResult;
use umf_oci::registry::{ImageLayout, RegistryClient};
use umf_oci::staging::{BuildStaging, StagingError};

mod partition;
mod run;
mod uki;
mod validate;

use partition::{compute_disk_plan, populate_esp, write_gpt, write_rootfs_partition};
use run::run_all_run_directives;
use validate::{
    check_unwired_directives, pick_bootloader, pick_entrypoint, pick_rootfs, require_firmware,
    validate_ast_for_vm,
};

// ── Constants ───────────────────────────────────────────────────────────────

/// Logical block size used for the produced disk. The whole pipeline assumes
/// 512-byte sectors; OVMF + every common hypervisor handles this fine and
/// there is no benefit on a VM build to using 4 K logical sectors at L0.
pub const LOGICAL_BLOCK_SIZE: u64 = 512;

/// Default size of the EFI System Partition. The spec mandates 500 MiB
/// (`docs/specification.md` FIRMWARE section). Override via
/// [`DiskBuildOptions::esp_size_bytes`].
pub const DEFAULT_ESP_SIZE_BYTES: u64 = 500 * 1024 * 1024;

/// Default overall disk image size: 2 GiB. Covers the ESP (500 MiB), a
/// ROOTFS partition (~1.5 GiB, ample for an Alpine minirootfs plus kernel
/// plus modules), and GPT overhead. Override via
/// [`DiskBuildOptions::disk_size_bytes`].
///
/// Sparse — only blocks actually written consume backing storage, so the
/// on-disk footprint is closer to a few tens of MiB for a typical build.
pub const DEFAULT_DISK_SIZE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Mount tag the host advertises for the 9p staging-dir share to VM RUN
/// guests. Mirrored in the run-flavour initramfs's mount command.
pub(crate) const MOUNT_TAG_STAGING: &str = "umfstage";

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
    /// next via `ADD --from=`) are deferred.
    #[error(
        "VM target currently supports single-stage builds only (got {0} stages); \
         multi-stage VM support lands in a follow-up"
    )]
    MultiStageNotSupported(usize),

    /// Bootable builds (VM / bare metal) require `FROM` to resolve to a
    /// kernel artifact — `FROM scratch` is rejected when `FIRMWARE` is
    /// present (no kernel source).
    #[error(
        "bootable build requires FROM to resolve to a kernel artifact \
         (got `FROM scratch` with FIRMWARE set — no kernel source)"
    )]
    VmRequiresKernelFromRef,

    /// FIRMWARE directive is required for a bootable build — its presence is
    /// what marks bootable intent (VM or bare metal).
    #[error(
        "FIRMWARE is required for a bootable build (`none` = bare metal, `uefi`/`uefi-secure` = VM)"
    )]
    MissingFirmware,

    /// `FIRMWARE uefi-secure` was declared but Secure Boot key delivery is
    /// not implemented yet.
    #[error("FIRMWARE uefi-secure: Secure Boot key delivery is deferred")]
    SecureBootNotImplemented,

    /// BOOTLOADER kind isn't implemented in this release. `systemd-boot` and
    /// `none` ship; `grub` lands later.
    #[error("BOOTLOADER {0} is not implemented in this release")]
    UnsupportedBootloader(&'static str),

    /// `BOOTLOADER none` packages the kernel as a UKI, which requires
    /// `ukify` (systemd-ukify) on `PATH`. Unlike erofs there is no fallback:
    /// a UKI is the only way to boot with no bootloader.
    #[error(
        "BOOTLOADER none builds a UKI, which requires `ukify` (systemd-ukify) on PATH — \
         install it, or use `BOOTLOADER systemd-boot`"
    )]
    UkifyUnavailable,

    /// `ukify` was invoked but failed to assemble the UKI.
    #[error("UKI assembly (ukify) failed: {0}")]
    UkifyFailed(String),

    /// A directive that isn't yet wired into the VM target was encountered.
    /// ADD / SHELL / USER / WORKDIR are deferred to follow-ups; this error
    /// makes the situation visible rather than silently dropping the
    /// directive.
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

    /// Rootfs resolution failed (registry and cache both missed).
    #[error("rootfs resolution: {0}")]
    RootfsResolve(#[from] RootfsResolveError),

    /// FROM-kernel resolution failed (registry and cache both missed, or the
    /// resolved artifact wasn't labelled as a kernel).
    #[error("FROM kernel resolution: {0}")]
    FromKernelResolve(#[from] FromKernelResolveError),

    /// FROM-kernel layers unpacked into staging, but no `boot/vmlinuz-*` or
    /// `lib/modules/<release>/` layout could be detected.
    #[error("kernel layout: {0}")]
    KernelLayout(#[from] KernelLayoutError),

    /// Staging error (tempdir creation, tar unpack, …).
    #[error("staging: {0}")]
    Staging(#[from] StagingError),

    /// ROOTFS partition (squashfs) emit error.
    #[error("rootfs filesystem: {0}")]
    Filesystem(#[from] FilesystemError),

    /// Initramfs generation error.
    #[error("initrd: {0}")]
    Initrd(#[from] InitrdError),

    /// Runtime-config (EXPOSE / ENABLE / DISABLE / HOSTNAME / LOCALE /
    /// TIMEZONE) emission failed.
    #[error("runtime config: {0}")]
    RuntimeConfig(#[from] RuntimeConfigError),

    /// One of the AST's `RUN` directives failed to execute in the
    /// micro-VM.
    #[error("vm runner: {0}")]
    RunStep(#[from] crate::vm_runner::RunStepError),

    /// A VM `RUN` step exited with a non-zero status — the build
    /// shouldn't continue stacking layers on a failed step.
    #[error(
        "RUN exited with status {exit_code} (command: {command})\n\
         --- serial output ---\n{serial_output}\n--- end ---"
    )]
    RunStepFailed {
        /// The shell command that failed.
        command: String,
        /// Exit code the guest reported.
        exit_code: i32,
        /// Captured guest stdout/stderr — primary diagnostic.
        serial_output: String,
    },

    /// The AST had a `RUN` directive but `qemu_path` wasn't set in the
    /// builder options. The host-requirements preflight should normally
    /// catch this earlier.
    #[error("RUN requires `qemu_path` in DiskBuildOptions (the CLI sets this from `umf doctor`)")]
    RunWithoutQemu,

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
/// Defaults: 2 GiB total disk, 500 MiB ESP (matching the spec), no overrides.
/// Pass `&DiskBuildOptions::default()` for the conventional VM build.
#[derive(Debug, Clone)]
pub struct DiskBuildOptions {
    /// Total size of the produced disk image, in bytes. Default
    /// [`DEFAULT_DISK_SIZE_BYTES`].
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
    /// Short-circuits the ROOTFS resolver chain — primarily a test seam.
    pub rootfs_path_override: Option<PathBuf>,
    /// Registry reference to try when resolving the rootfs, e.g.
    /// `"registry.example.com/library/alpine:3.21.0"`. `None` skips
    /// the registry step of the chain (cache still runs).
    pub rootfs_registry_ref: Option<String>,
    /// Explicit path to a kernel tarball (gzipped or plain). The tarball
    /// is expected to expose `boot/vmlinuz-<release>` and
    /// `lib/modules/<release>/`. Short-circuits the FROM-kernel resolver.
    /// Test seam — no CLI flag exposes this; sovereign builds use the
    /// upcoming registry-URL replacement mechanism instead.
    pub from_kernel_path_override: Option<PathBuf>,
    /// Registry reference to try when resolving the FROM kernel artifact,
    /// e.g. `"ghcr.io/imagilux/kernel-linux:7.0"`. `None` skips the registry
    /// step (cache + override still work).
    pub from_kernel_registry_ref: Option<String>,
    /// When `Some`, the unpacked staging directory is persisted at the given
    /// path after the build finishes (otherwise it's dropped with the
    /// tempdir). Useful for inspection.
    pub staging_keep_path: Option<PathBuf>,
    /// Path to `qemu-system-x86_64` (or the equivalent for the target
    /// architecture) for VM RUN steps. Required when the AST has at least
    /// one `RUN` directive. The host-requirements preflight fills this in.
    pub qemu_path: Option<PathBuf>,
    /// Whether `/dev/kvm` is accessible — picks between hardware
    /// acceleration and TCG software emulation for VM RUN steps.
    pub kvm_available: bool,
    /// CPU architecture the produced disk targets. Drives the UEFI
    /// fallback filename (`BOOTX64.EFI` vs `BOOTAA64.EFI`), the QEMU
    /// binary name for RUN steps, and the systemd-boot binary's name on
    /// the host-fallback path. Defaults to [`Architecture::host`].
    pub architecture: Architecture,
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
            from_kernel_path_override: None,
            from_kernel_registry_ref: None,
            staging_keep_path: None,
            qemu_path: None,
            kvm_available: false,
            architecture: Architecture::host(),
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
    /// Where the FROM kernel artifact came from. Always present on a
    /// successful VM build — the kernel is mandatory.
    pub kernel_source: FromKernelProvenance,
    /// Kernel layout in staging — release identifier + on-disk paths for
    /// `vmlinuz` and the modules tree. Always present on a successful VM
    /// build (consumers: initramfs generator, ESP populator).
    pub kernel_layout: KernelLayout,
    /// Summary of the generated initramfs. `None` when ENTRYPOINT is a
    /// binary path (unikernel) or `none`; populated when ENTRYPOINT selects
    /// an init system (`systemd` / `openrc`).
    pub initrd_report: Option<InitrdReport>,
    /// Summary of the runtime-config directives that wrote into staging
    /// (HOSTNAME / LOCALE / TIMEZONE / EXPOSE / ENABLE / DISABLE). `None`
    /// when no staging tree was created (no ROOTFS / KERNEL).
    pub runtime_config: Option<RuntimeConfigReport>,
    /// One report per `RUN` directive in the AST, in source order. Empty
    /// when no RUN steps were executed.
    pub run_step_reports: Vec<RunStepResult>,
    /// First byte of the ROOTFS partition within the disk file (`None`
    /// when no L1+ staging needed a partition).
    pub rootfs_start_bytes: Option<u64>,
    /// Length of the ROOTFS partition in bytes.
    pub rootfs_size_bytes: Option<u64>,
    /// Filesystem path the unpacked rootfs staging tree was persisted at,
    /// when [`DiskBuildOptions::staging_keep_path`] was set. `None` means
    /// the staging was dropped at the end of the build (default behaviour).
    pub staging_path: Option<PathBuf>,
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Build the extra kernel-cmdline fragment for an appliance build — a
/// binary `ENTRYPOINT` runs directly as PID 1, so the kernel needs
/// `init=<binary>` (with any args after `--`, which the kernel passes to
/// init). Returns `None` for init-system (`systemd`/`openrc`) and `none`
/// ENTRYPOINTs, where the default init / generated initramfs handles PID 1.
/// The leading space lets the caller append it to the `options` line
/// unconditionally (`None` → empty → cmdline unchanged).
fn appliance_init_cmdline(init: &EntrypointInit) -> Option<String> {
    let argv: Vec<String> = match init {
        // Shell form preserves the command as one string; split on
        // whitespace to recover argv (the binary path + its args).
        EntrypointInit::Path(s) => s.value.split_whitespace().map(str::to_string).collect(),
        EntrypointInit::Exec(v) => v.iter().map(|s| s.value.clone()).collect(),
        EntrypointInit::Systemd | EntrypointInit::OpenRc | EntrypointInit::None => return None,
    };
    let (binary, args) = argv.split_first()?;
    let mut frag = format!(" init={binary}");
    if !args.is_empty() {
        // Everything after `--` on the kernel cmdline is handed to init as
        // its argv. The kernel cmdline tokenizer honours double quotes, so
        // quote any arg containing whitespace.
        frag.push_str(" --");
        for arg in args {
            frag.push(' ');
            if arg.bytes().any(|b| b.is_ascii_whitespace()) {
                frag.push('"');
                frag.push_str(&arg.replace('"', "\\\""));
                frag.push('"');
            } else {
                frag.push_str(arg);
            }
        }
    }
    Some(frag)
}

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
#[tracing::instrument(
        level = "info",
        name = "umf.build.vm",
    skip(ast, layout, registry, options),
    fields(disk = %disk_path.display())
)]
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
    let entrypoint_init = pick_entrypoint(stage)
        .cloned()
        .unwrap_or(EntrypointInit::Systemd);
    check_unwired_directives(stage)?;

    if firmware == FirmwareKind::UefiSecure {
        return Err(DiskBuildError::SecureBootNotImplemented);
    }

    let plan = compute_disk_plan(options)?;

    // FROM is the kernel artifact for VM builds; `validate_ast_for_vm` has
    // already rejected the `FROM scratch` case.
    let from_kernel_ref = match &stage.from.source {
        FromSource::Reference(s) => s.value.as_str().to_string(),
        FromSource::Scratch => unreachable!("validate_ast_for_vm rejects FROM scratch"),
    };

    info!(
        disk = %disk_path.display(),
        from_kernel = %from_kernel_ref,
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

    let resolved_bootloader = match &bootloader {
        BootloaderKind::None => None,
        kind => Some(
            resolve_bootloader(
                kind.clone(),
                options.architecture,
                registry,
                layout,
                options.bootloader_path_override.as_deref(),
                options.bootloader_registry_ref.as_deref(),
            )
            .await?,
        ),
    };

    // Resolve FROM as a kernel artifact (label-checked at introspection time).
    let from_kernel = resolve_from_kernel(
        &from_kernel_ref,
        registry,
        layout,
        options.from_kernel_path_override.as_deref(),
        options.from_kernel_registry_ref.as_deref(),
    )
    .await?;
    let kernel_source = from_kernel.provenance.clone();

    // Build the union L1 + L2 staging:
    //   1. ROOTFS layers (L1, optional — `ROOTFS none` skips this).
    //   2. FROM kernel layers (L2, mandatory — vmlinuz + modules).
    let mut staging = BuildStaging::new()?;
    let rootfs_source = if let Some(reference) = rootfs_directive {
        let art = resolve_rootfs(
            reference,
            options.architecture,
            registry,
            layout,
            options.rootfs_path_override.as_deref(),
            options.rootfs_registry_ref.as_deref(),
        )
        .await?;
        for layer in &art.layers {
            staging.unpack_tarball(layer)?;
        }
        Some(art.provenance.clone())
    } else {
        None
    };
    for layer in &from_kernel.layers {
        staging.unpack_tarball(layer)?;
    }
    let kernel_layout = detect_kernel_layout(&staging)?;

    // Runtime config (HOSTNAME / LOCALE / TIMEZONE / EXPOSE / ENABLE /
    // DISABLE / ENTRYPOINT) writes into staging's /etc tree.
    let runtime_config_report = Some(apply_runtime_config(stage, &mut staging)?);

    // RUN steps: each spawns a micro-VM whose root is the staging tree (via
    // 9p), executes the command, captures the exit code, and continues.
    let run_step_reports = run_all_run_directives(stage, &staging, &kernel_layout, options).await?;

    // Initramfs generation: triggered when ENTRYPOINT selects an init system
    // (systemd / openrc). Binary-path or `none` ENTRYPOINTs skip it.
    let (initrd_report, initrd_bytes) = if entrypoint_init.is_init_system() {
        let (bytes, report) = generate_initramfs(&staging, &kernel_layout)?;
        (Some(report), Some(bytes))
    } else {
        debug!(
            ?entrypoint_init,
            "initramfs: skipped (ENTRYPOINT is not an init system)"
        );
        (None, None)
    };

    let part_layout = write_gpt(disk_path, &plan, true)?;
    let esp_start = part_layout.esp_first_lba * LOGICAL_BLOCK_SIZE;
    let esp_size = part_layout.esp_size_lba * LOGICAL_BLOCK_SIZE;

    // Appliance shape: a binary ENTRYPOINT becomes the kernel's `init=`,
    // so it runs as PID 1 directly (no init system, no initramfs). Empty
    // for init-system builds, leaving the cmdline unchanged.
    let extra_cmdline = appliance_init_cmdline(&entrypoint_init).unwrap_or_default();

    populate_esp(
        disk_path,
        esp_start,
        esp_size,
        resolved_bootloader.as_ref(),
        &kernel_layout,
        initrd_bytes
            .as_deref()
            .zip(initrd_report.as_ref().map(|r| r.filename.as_str())),
        options.architecture,
        &extra_cmdline,
    )?;

    let (rootfs_start_bytes, rootfs_size_bytes) =
        match (part_layout.rootfs_first_lba, part_layout.rootfs_size_lba) {
            (Some(first), Some(size)) => {
                let start = first * LOGICAL_BLOCK_SIZE;
                let length = size * LOGICAL_BLOCK_SIZE;
                write_rootfs_partition(disk_path, start, length, &staging)?;
                (Some(start), Some(length))
            }
            _ => (None, None),
        };

    let staging_path = match &options.staging_keep_path {
        Some(target) => Some(persist_staging(staging, target)?),
        None => None,
    };

    Ok(DiskBuildOutput {
        disk_path: disk_path.to_path_buf(),
        disk_size_bytes: plan.disk_size_bytes,
        esp_start_bytes: esp_start,
        esp_size_bytes: esp_size,
        firmware,
        bootloader,
        bootloader_source: resolved_bootloader.map(|a| a.source),
        rootfs_source,
        kernel_source,
        kernel_layout,
        initrd_report,
        runtime_config: runtime_config_report,
        run_step_reports,
        rootfs_start_bytes,
        rootfs_size_bytes,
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
            crate::fsutil::copy_dir_recursive(&detached, target)?;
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

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::disk::partition::PartitionView;
    use fatfs::{FileSystem, FsOptions};
    use std::fs;
    use std::fs::OpenOptions;
    use std::io::{Read, Seek, SeekFrom};
    use tempfile::tempdir;
    use umf_parser::parse;

    fn fake_efi_bytes() -> Vec<u8> {
        // Minimum prefix: PE/COFF "MZ" magic. Real systemd-boot binaries are
        // ~100 KiB; we only need a plausible header for the layout tests.
        let mut bytes = vec![b'M', b'Z', 0x90, 0x00];
        bytes.extend_from_slice(&[0u8; 252]);
        bytes
    }

    fn write_fake_efi_to(path: &Path) -> std::io::Result<()> {
        fs::write(path, fake_efi_bytes())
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

    fn options_with_overrides(dir: &Path, release: &str) -> DiskBuildOptions {
        let efi = dir.join("fake.efi");
        write_fake_efi_to(&efi).expect("seed efi");
        let kernel = dir.join("fake-kernel.tar");
        std::fs::write(&kernel, synthetic_kernel_tarball(release)).expect("seed kernel");
        DiskBuildOptions {
            bootloader_path_override: Some(efi),
            from_kernel_path_override: Some(kernel),
            ..DiskBuildOptions::default()
        }
    }

    /// Source used by the "minimal VM" tests below. ENTRYPOINT is a binary
    /// path so initramfs generation is skipped (no rootfs to feed it).
    const VM_SOURCE: &str = "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nBOOTLOADER systemd-boot\nENTRYPOINT /myapp\n";

    /// `FROM scratch + FIRMWARE` is caught at parse time by the validator,
    /// so this test isn't reachable through `parse()`. The builder-side
    /// guard ([`DiskBuildError::VmRequiresKernelFromRef`]) is defense in
    /// depth for callers that construct an AST directly; the parser-level
    /// rule has its own test in `umf-parser::validator`.
    #[tokio::test]
    #[ignore = "validator catches this at parse time; see umf-parser::validator::firmware_on_scratch_errors"]
    async fn rejects_from_scratch_when_firmware_present() {}

    #[tokio::test]
    async fn rejects_missing_firmware() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM imagilux/kernel-linux:7.0\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DiskBuildError::MissingFirmware));
    }

    #[tokio::test]
    async fn rejects_secure_boot_until_keys_implemented() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi-secure\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
        )
        .await
        .unwrap_err();
        assert!(matches!(err, DiskBuildError::SecureBootNotImplemented));
    }

    #[tokio::test]
    async fn rejects_grub_bootloader() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nBOOTLOADER grub\n")
            .expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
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
        let ast = parse("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nADD ./foo /bar\n")
            .expect("parse");
        let disk = dir.path().join("disk.img");
        let err = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
        )
        .await
        .unwrap_err();
        match err {
            DiskBuildError::DirectiveNotWired { directive, .. } => {
                assert_eq!(directive, "ADD")
            }
            other => panic!("expected DirectiveNotWired, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rejects_disk_too_small() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\n").expect("parse");
        let disk = dir.path().join("disk.img");
        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).expect("seed");
        let kernel = dir.path().join("fake-kernel.tar");
        std::fs::write(&kernel, synthetic_kernel_tarball("7.0")).expect("seed");
        let opts = DiskBuildOptions {
            disk_size_bytes: 64 * 1024,
            esp_size_bytes: 512 * 1024,
            bootloader_path_override: Some(efi),
            from_kernel_path_override: Some(kernel),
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
        let ast = parse(VM_SOURCE).expect("parse");
        let disk = dir.path().join("disk.img");

        let out = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
        )
        .await
        .expect("build_vm");

        let bytes = fs::read(&disk).expect("read disk");
        assert_eq!(bytes.len(), DEFAULT_DISK_SIZE_BYTES as usize);
        let gpt_signature =
            &bytes[(LOGICAL_BLOCK_SIZE as usize)..(LOGICAL_BLOCK_SIZE as usize + 8)];
        assert_eq!(gpt_signature, b"EFI PART");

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
        let efi = root.open_dir("EFI").expect("EFI dir");
        let boot = efi.open_dir("BOOT").expect("BOOT dir");
        let mut bootx = boot.open_file("BOOTX64.EFI").expect("BOOTX64.EFI");
        let mut buf = Vec::new();
        bootx.read_to_end(&mut buf).expect("read");
        assert_eq!(&buf[..2], b"MZ");

        // The FROM kernel artifact's vmlinuz landed on the ESP.
        let mut vmlinuz = root.open_file("vmlinuz-7.0").expect("vmlinuz-7.0 on ESP");
        let mut vbuf = Vec::new();
        vmlinuz.read_to_end(&mut vbuf).expect("read vmlinuz");
        assert_eq!(vbuf, b"fake-kernel-image");
    }

    #[tokio::test]
    async fn rootfs_and_from_kernel_layer_into_shared_staging() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let release = "7.0";
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS alpine:3.21.0\n\
             ENTRYPOINT systemd\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        let mut rootfs_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut rootfs_bytes);
            b.mode(tar::HeaderMode::Deterministic);
            for (path, payload) in [
                ("etc/os-release", &b"NAME=\"Alpine Linux\"\n"[..]),
                ("bin/busybox", &b"#fake-busybox-ELF"[..]),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(payload.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, path, payload).unwrap();
            }
            b.finish().unwrap();
        }
        let rootfs_tarball = dir.path().join("rootfs.tar");
        std::fs::write(&rootfs_tarball, &rootfs_bytes).expect("seed");

        let kernel_tarball = dir.path().join("kernel.tar");
        std::fs::write(&kernel_tarball, synthetic_kernel_tarball(release)).expect("seed");

        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).expect("seed efi");

        let staging_keep = dir.path().join("kept");
        let opts = DiskBuildOptions {
            bootloader_path_override: Some(efi),
            rootfs_path_override: Some(rootfs_tarball.clone()),
            from_kernel_path_override: Some(kernel_tarball),
            staging_keep_path: Some(staging_keep.clone()),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .expect("build_vm");

        match out.rootfs_source {
            Some(crate::resolver::RootfsProvenance::Override(p)) => {
                assert_eq!(p, rootfs_tarball)
            }
            other => panic!("expected RootfsProvenance::Override, got {other:?}"),
        }
        match out.kernel_source {
            crate::resolver::FromKernelProvenance::Override(_) => {}
            other => panic!("expected FromKernelProvenance::Override, got {other:?}"),
        }
        assert_eq!(out.kernel_layout.release, release);

        let kept = out.staging_path.expect("staging persisted");
        assert!(kept.join("etc/os-release").is_file());
        assert!(kept.join(format!("boot/vmlinuz-{release}")).is_file());
        assert!(
            kept.join(format!("lib/modules/{release}/kernel/fs/ext4.ko"))
                .is_file(),
        );
    }

    #[tokio::test]
    async fn rootfs_partition_emitted_with_squashfs_magic() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS alpine:3.21.0\n\
             ENTRYPOINT systemd\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        let mut rootfs_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut rootfs_bytes);
            b.mode(tar::HeaderMode::Deterministic);
            for (path, payload) in [
                ("etc/os-release", &b"NAME=\"Alpine Linux\"\n"[..]),
                ("bin/busybox", &b"#fake-busybox-ELF"[..]),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(payload.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, path, payload).unwrap();
            }
            b.finish().unwrap();
        }
        let rootfs_tarball = dir.path().join("rootfs.tar");
        std::fs::write(&rootfs_tarball, &rootfs_bytes).unwrap();

        let kernel_tarball = dir.path().join("kernel.tar");
        std::fs::write(&kernel_tarball, synthetic_kernel_tarball("7.0")).unwrap();

        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).unwrap();

        let opts = DiskBuildOptions {
            bootloader_path_override: Some(efi),
            rootfs_path_override: Some(rootfs_tarball),
            from_kernel_path_override: Some(kernel_tarball),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .expect("build_vm");

        let rootfs_start = out.rootfs_start_bytes.expect("rootfs partition exists");
        let rootfs_size = out.rootfs_size_bytes.expect("rootfs size exists");
        assert!(rootfs_size > 0);
        assert!(rootfs_start > out.esp_start_bytes + out.esp_size_bytes - LOGICAL_BLOCK_SIZE);

        let mut disk_file = std::fs::File::open(&disk).expect("open disk");
        disk_file.seek(SeekFrom::Start(rootfs_start)).expect("seek");
        let mut magic = [0u8; 4];
        disk_file.read_exact(&mut magic).expect("read magic");
        assert_eq!(&magic, &[0x68, 0x73, 0x71, 0x73], "missing squashfs magic");

        // The ESP carries /vmlinuz-7.0 + /loader/entries/umf.conf.
        let esp_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .expect("reopen esp");
        let view = PartitionView::new(esp_file, out.esp_start_bytes, out.esp_size_bytes);
        let fs = FileSystem::new(view, FsOptions::new()).expect("mount esp");
        let root = fs.root_dir();
        let mut vmlinuz = root.open_file("vmlinuz-7.0").expect("vmlinuz");
        let mut bytes = Vec::new();
        vmlinuz.read_to_end(&mut bytes).expect("read");
        assert_eq!(bytes, b"fake-kernel-image");

        let loader_dir = root.open_dir("loader").expect("loader");
        let entries_dir = loader_dir.open_dir("entries").expect("entries");
        let mut entry = entries_dir.open_file("umf.conf").expect("umf.conf");
        let mut entry_bytes = Vec::new();
        entry.read_to_end(&mut entry_bytes).expect("read entry");
        let entry_str = std::str::from_utf8(&entry_bytes).expect("utf-8");
        assert!(
            entry_str.contains("linux /vmlinuz-7.0"),
            "entry: {entry_str}"
        );
        assert!(entry_str.contains("rootfstype=squashfs"));
    }

    #[tokio::test]
    async fn initramfs_generated_when_entrypoint_is_init_system() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let release = "7.0";
        // ENTRYPOINT systemd → initramfs generation runs.
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS alpine:3.21.0\n\
             ENTRYPOINT systemd\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        let mut rootfs_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut rootfs_bytes);
            b.mode(tar::HeaderMode::Deterministic);
            for (path, payload) in [
                ("etc/os-release", &b"NAME=\"Alpine Linux\"\n"[..]),
                ("bin/busybox", &b"#fake-busybox-ELF"[..]),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(payload.len() as u64);
                h.set_mode(0o755);
                h.set_cksum();
                b.append_data(&mut h, path, payload).unwrap();
            }
            b.finish().unwrap();
        }
        let rootfs_tarball = dir.path().join("rootfs.tar");
        std::fs::write(&rootfs_tarball, &rootfs_bytes).unwrap();

        let mut kernel_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut kernel_bytes);
            b.mode(tar::HeaderMode::Deterministic);
            for (path, payload) in [
                (format!("boot/vmlinuz-{release}"), &b"fake-kernel"[..]),
                (
                    format!("lib/modules/{release}/kernel/fs/squashfs/squashfs.ko"),
                    &b"SQFS"[..],
                ),
            ] {
                let mut h = tar::Header::new_gnu();
                h.set_size(payload.len() as u64);
                h.set_mode(0o644);
                h.set_cksum();
                b.append_data(&mut h, &path, payload).unwrap();
            }
            b.finish().unwrap();
        }
        let kernel_tarball = dir.path().join("kernel.tar");
        std::fs::write(&kernel_tarball, &kernel_bytes).unwrap();

        let efi = dir.path().join("fake.efi");
        write_fake_efi_to(&efi).unwrap();

        let opts = DiskBuildOptions {
            bootloader_path_override: Some(efi),
            rootfs_path_override: Some(rootfs_tarball),
            from_kernel_path_override: Some(kernel_tarball),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(&ast, &layout, None, &disk, &opts)
            .await
            .expect("build_vm");

        let report = out.initrd_report.expect("initrd_report present");
        assert_eq!(report.filename, format!("initramfs-{release}.img"));
        assert!(report.modules_count >= 1, "report: {report:?}");

        let esp_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .expect("reopen esp");
        let view = PartitionView::new(esp_file, out.esp_start_bytes, out.esp_size_bytes);
        let fs = FileSystem::new(view, FsOptions::new()).expect("mount esp");
        let root = fs.root_dir();

        let mut initrd_file = root.open_file(&report.filename).expect("initramfs on ESP");
        let mut initrd_bytes = Vec::new();
        initrd_file.read_to_end(&mut initrd_bytes).expect("read");
        assert_eq!(&initrd_bytes[..2], &[0x1f, 0x8b], "initramfs not gzip");

        let loader_dir = root.open_dir("loader").expect("loader");
        let entries_dir = loader_dir.open_dir("entries").expect("entries");
        let mut entry = entries_dir.open_file("umf.conf").expect("umf.conf");
        let mut entry_bytes = Vec::new();
        entry.read_to_end(&mut entry_bytes).expect("read entry");
        let entry_str = std::str::from_utf8(&entry_bytes).expect("utf-8");
        assert!(entry_str.contains(&format!("initrd /{}", report.filename)));
    }

    #[tokio::test]
    async fn binary_entrypoint_bootloader_none_builds_a_uki() {
        // BOOTLOADER none + a binary ENTRYPOINT → a UKI on the ESP fallback
        // path (no loader entry, no loose kernel), with `init=/myapp` baked
        // into the embedded cmdline and no initramfs (appliance shape).
        // Requires ukify, so skip when it's unavailable.
        if !uki::ukify_available() {
            eprintln!("skipping UKI build test: ukify (systemd-ukify) not installed");
            return;
        }
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER none\n\
             ROOTFS none\n\
             ENTRYPOINT /myapp\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        let out = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
        )
        .await
        .expect("build_vm");

        assert!(out.initrd_report.is_none());
        assert!(out.bootloader_source.is_none());

        let esp_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&disk)
            .expect("reopen esp");
        let view = PartitionView::new(esp_file, out.esp_start_bytes, out.esp_size_bytes);
        let fs = FileSystem::new(view, FsOptions::new()).expect("mount esp");
        let root = fs.root_dir();

        // The UKI is at the firmware fallback path; there is no loader/ tree.
        assert!(
            root.open_dir("loader").is_err(),
            "UKI build must not write a loader/ tree"
        );
        let boot = root
            .open_dir("EFI")
            .expect("EFI")
            .open_dir("BOOT")
            .expect("BOOT");
        let mut uki = boot.open_file("BOOTX64.EFI").expect("UKI at fallback path");
        let mut uki_bytes = Vec::new();
        uki.read_to_end(&mut uki_bytes).expect("read uki");
        assert_eq!(&uki_bytes[..2], b"MZ", "UKI must be a PE/EFI binary");
        let needle = b"init=/myapp";
        assert!(
            uki_bytes.windows(needle.len()).any(|w| w == needle),
            "UKI must embed `init=/myapp` in its cmdline"
        );
    }

    #[tokio::test]
    async fn firmware_none_builds_a_bare_metal_disk() {
        // `FIRMWARE none` (bare metal) routes to the same bootable disk
        // build as `uefi`; the only difference is the recorded firmware kind.
        // Uses BOOTLOADER none (UKI), so it needs ukify — skip without it.
        if !uki::ukify_available() {
            eprintln!("skipping bare-metal disk test: ukify (systemd-ukify) not installed");
            return;
        }
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE none\n\
             BOOTLOADER none\n\
             ROOTFS none\n\
             ENTRYPOINT /myapp\n",
        )
        .expect("parse");
        let disk = dir.path().join("disk.img");

        let out = build_vm(
            &ast,
            &layout,
            None,
            &disk,
            &options_with_overrides(dir.path(), "7.0"),
        )
        .await
        .expect("build_vm (bare metal)");

        assert_eq!(out.firmware, FirmwareKind::None);
        assert!(disk.is_file(), "bare-metal disk image should be written");
    }

    // ── appliance_init_cmdline (pure helper) ────────────────────────────
    fn sp(s: &str) -> umf_core::ast::Spanned<String> {
        umf_core::ast::Spanned::new(s.to_string(), umf_core::ast::Span::new(0, 0))
    }

    #[test]
    fn unikernel_cmdline_path_form() {
        assert_eq!(
            appliance_init_cmdline(&EntrypointInit::Path(sp("/myapp"))),
            Some(" init=/myapp".to_string())
        );
        assert_eq!(
            appliance_init_cmdline(&EntrypointInit::Path(sp("/myapp --flag value"))),
            Some(" init=/myapp -- --flag value".to_string())
        );
    }

    #[test]
    fn unikernel_cmdline_exec_form_quotes_whitespace_args() {
        let argv = vec![sp("/usr/sbin/nginx"), sp("-g"), sp("daemon off;")];
        assert_eq!(
            appliance_init_cmdline(&EntrypointInit::Exec(argv)),
            Some(" init=/usr/sbin/nginx -- -g \"daemon off;\"".to_string())
        );
    }

    #[test]
    fn unikernel_cmdline_none_for_init_systems_and_none() {
        assert_eq!(appliance_init_cmdline(&EntrypointInit::Systemd), None);
        assert_eq!(appliance_init_cmdline(&EntrypointInit::OpenRc), None);
        assert_eq!(appliance_init_cmdline(&EntrypointInit::None), None);
    }
}
