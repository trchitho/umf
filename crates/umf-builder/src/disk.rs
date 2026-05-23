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

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions};
use gpt::mbr::ProtectiveMBR;
use gpt::{GptConfig, partition_types};
use thiserror::Error;
use tracing::{debug, info};
use umf_core::architecture::Architecture;
use umf_core::ast::{
    Ast, BootloaderKind, Directive, EntrypointInit, FirmwareKind, FromSource, RootfsSource, Stage,
};

use crate::filesystem::FilesystemError;
use crate::initrd::{InitrdError, InitrdReport, generate_initramfs};
use crate::kernel::{KernelLayout, KernelLayoutError, detect_kernel_layout};
use crate::resolver::{
    BootloaderArtifact, BootloaderResolveError, FromKernelProvenance, FromKernelResolveError,
    RootfsProvenance, RootfsResolveError, resolve_bootloader, resolve_from_kernel, resolve_rootfs,
};
use crate::runtime_config::{RuntimeConfigError, RuntimeConfigReport, apply_runtime_config};
use crate::vm_runner::{RunStepConfig, RunStepResult, run_step_vm};
use umf_oci::registry::{ImageLayout, RegistryClient};
use umf_oci::staging::{BuildStaging, StagingError};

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

/// Reserved sectors per GPT header + partition table (in 512-byte LBAs).
/// The on-disk GPT spec uses LBA 0 for the protective MBR, LBA 1 for the
/// primary header, LBA 2..=33 for the primary entry array, and the same
/// shape mirrored at end-of-disk for the backup. 34 LBAs ≈ 17 KiB per side.
const GPT_RESERVED_LBA: u64 = 34;

/// Minimum disk-too-small threshold for the ROOTFS partition. Set just
/// large enough to fit a SquashFS header + a small rootfs (~32 MiB).
const DEFAULT_ROOTFS_MIN_SIZE_BYTES: u64 = 32 * 1024 * 1024;

/// FAT volume label written into the ESP. FAT32 volume labels are
/// exactly 11 bytes (padded with spaces) — adjusting requires an
/// equally-long replacement.
const ESP_VOLUME_LABEL: &[u8; 11] = b"UMF-ESP    ";

/// systemd-boot entry filename UMF emits under `<ESP>/loader/entries/`.
/// `loader.conf`'s `default` key references this name (minus the `.conf`
/// suffix).
const LOADER_ENTRY_NAME: &str = "umf.conf";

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

    /// VM builds require `FROM` to resolve to a kernel artifact —
    /// `FROM scratch` is rejected when `FIRMWARE` is present (no kernel
    /// source).
    #[error(
        "VM build requires FROM to resolve to a kernel artifact \
         (got `FROM scratch` with FIRMWARE set — no kernel source)"
    )]
    VmRequiresKernelFromRef,

    /// FIRMWARE directive is required for the VM target — its presence is
    /// what marks VM intent.
    #[error("FIRMWARE is required for the VM target (only `uefi` and `uefi-secure` accepted)")]
    MissingFirmware,

    /// `FIRMWARE uefi-secure` was declared but Secure Boot key delivery is
    /// not implemented yet.
    #[error("FIRMWARE uefi-secure: Secure Boot key delivery is deferred")]
    SecureBootNotImplemented,

    /// BOOTLOADER kind isn't implemented in this release. `systemd-boot` and
    /// `none` ship; `grub` lands later.
    #[error("BOOTLOADER {0} is not implemented in this release")]
    UnsupportedBootloader(&'static str),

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

/// Walk the directive list in source order, picking out every `RUN`
/// directive and executing it in the micro-VM. ENV directives encountered
/// along the way accumulate into the environment subsequent RUN steps see.
async fn run_all_run_directives(
    stage: &Stage,
    staging: &BuildStaging,
    kernel: &KernelLayout,
    options: &DiskBuildOptions,
) -> Result<Vec<RunStepResult>, DiskBuildError> {
    use std::collections::BTreeMap;
    use umf_core::ast::RunCommand;

    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut reports: Vec<RunStepResult> = Vec::new();

    for directive in &stage.directives {
        match directive {
            Directive::Env(e) => {
                env.insert(e.key.value.to_string(), e.value.value.to_string());
            }
            Directive::Run(r) => {
                let qemu_path = options
                    .qemu_path
                    .clone()
                    .ok_or(DiskBuildError::RunWithoutQemu)?;
                let command = match &r.command {
                    RunCommand::Shell(s) => s.value.clone(),
                    RunCommand::Exec(argv) => argv
                        .iter()
                        .map(|a| shell_quote(&a.value))
                        .collect::<Vec<_>>()
                        .join(" "),
                };
                let mut config =
                    RunStepConfig::new(qemu_path, options.kvm_available, command.clone());
                config.env = env.clone();

                let result = run_step_vm(staging, kernel, &config).await?;
                if result.exit_code != 0 {
                    return Err(DiskBuildError::RunStepFailed {
                        command: command.clone(),
                        exit_code: result.exit_code,
                        serial_output: result.serial_output.clone(),
                    });
                }
                reports.push(result);
            }
            _ => {}
        }
    }

    Ok(reports)
}

/// Conservative single-quote shell escape — wrap in single quotes,
/// escape embedded single quotes by closing-and-reopening with an
/// escaped literal. Used for `RUN` exec-form → shell translation.
fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str(r"'\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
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
        FromSource::Reference(_) => Ok(stage),
        FromSource::Scratch => Err(DiskBuildError::VmRequiresKernelFromRef),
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

/// Pull the `ENTRYPOINT <init>` directive out of the stage.
fn pick_entrypoint(stage: &Stage) -> Option<&EntrypointInit> {
    for directive in &stage.directives {
        if let Directive::Entrypoint(e) = directive {
            return Some(&e.init);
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
            | Directive::Label(_)
            | Directive::Env(_)
            | Directive::Arg(_)
            | Directive::Entrypoint(_)
            | Directive::Expose(_)
            | Directive::Enable(_)
            | Directive::Disable(_)
            | Directive::Hostname(_)
            | Directive::Locale(_)
            | Directive::Timezone(_) => {}

            Directive::Run(_) => {}
            Directive::Add(_)
            | Directive::Shell(_)
            | Directive::User(_)
            | Directive::Workdir(_) => {
                return Err(DiskBuildError::DirectiveNotWired {
                    directive: directive_name(directive),
                    hint: "lands in a follow-up — ADD / SHELL / USER / WORKDIR are not yet wired into the VM target",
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
    /// Minimum reasonable ROOTFS size — used for the disk-too-small check
    /// when we're about to allocate a second partition. Set just large
    /// enough to fit a SquashFS header + a small rootfs (~32 MiB).
    rootfs_min_size_bytes: u64,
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
        rootfs_min_size_bytes: DEFAULT_ROOTFS_MIN_SIZE_BYTES,
    })
}

// ── GPT emission ────────────────────────────────────────────────────────────

/// Where each partition ended up after [`write_gpt`].
#[derive(Debug, Clone, Copy)]
struct PartitionLayout {
    esp_first_lba: u64,
    esp_size_lba: u64,
    rootfs_first_lba: Option<u64>,
    rootfs_size_lba: Option<u64>,
}

/// Create the disk file with the requested sparse length and lay down a
/// protective MBR (LBA 0), GPT primary header + table, ESP, and (when
/// `with_rootfs` is true) a ROOTFS partition filling the remaining space
/// up to the GPT backup. The `gpt` crate handles backup-header placement
/// at end-of-disk.
fn write_gpt(
    disk_path: &Path,
    plan: &DiskPlan,
    with_rootfs: bool,
) -> Result<PartitionLayout, DiskBuildError> {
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

    let esp_id = disk.add_partition("ESP", plan.esp_size_bytes, partition_types::EFI, 0, None)?;
    let esp = disk
        .partitions()
        .get(&esp_id)
        .ok_or_else(|| io::Error::other("gpt crate did not record the ESP it just added"))?
        .clone();
    let esp_first_lba = esp.first_lba;
    let esp_size_lba = esp.last_lba - esp.first_lba + 1;
    debug!(
        first_lba = esp_first_lba,
        size_lba = esp_size_lba,
        "ESP placed by GPT allocator",
    );

    let (rootfs_first_lba, rootfs_size_lba) = if with_rootfs {
        // Use whatever the GPT allocator says is free after the ESP, minus
        // the 33-sector cushion the backup needs at end-of-disk. The crate's
        // `find_free_sectors` reports `(start, length_in_lba)` tuples sorted
        // by `start`; take the largest after the ESP.
        let free = disk.find_free_sectors();
        let largest =
            free.into_iter()
                .max_by_key(|(_, len)| *len)
                .ok_or(DiskBuildError::DiskTooSmall {
                    disk: plan.disk_size_bytes,
                    required: plan.esp_size_bytes + plan.rootfs_min_size_bytes,
                })?;
        let rootfs_bytes = largest.1 * LOGICAL_BLOCK_SIZE;
        if rootfs_bytes < plan.rootfs_min_size_bytes {
            return Err(DiskBuildError::DiskTooSmall {
                disk: plan.disk_size_bytes,
                required: plan.esp_size_bytes + plan.rootfs_min_size_bytes,
            });
        }
        let rootfs_id =
            disk.add_partition("ROOTFS", rootfs_bytes, partition_types::LINUX_FS, 0, None)?;
        let rootfs = disk
            .partitions()
            .get(&rootfs_id)
            .ok_or_else(|| io::Error::other("gpt crate did not record the ROOTFS partition"))?
            .clone();
        debug!(
            first_lba = rootfs.first_lba,
            size_lba = rootfs.last_lba - rootfs.first_lba + 1,
            "ROOTFS placed by GPT allocator",
        );
        (
            Some(rootfs.first_lba),
            Some(rootfs.last_lba - rootfs.first_lba + 1),
        )
    } else {
        (None, None)
    };

    disk.write()?;
    Ok(PartitionLayout {
        esp_first_lba,
        esp_size_lba,
        rootfs_first_lba,
        rootfs_size_lba,
    })
}

// ── ESP install ─────────────────────────────────────────────────────────────

/// Format the ESP as FAT32 and populate it: install the bootloader at
/// the architecture's UEFI fallback path (`/EFI/BOOT/BOOTX64.EFI` for
/// x86_64, `/EFI/BOOT/BOOTAA64.EFI` for aarch64), copy
/// `vmlinuz-<release>` from the staging tree into the ESP root, write
/// the initramfs alongside it (when supplied), and emit the systemd-boot
/// `loader/loader.conf` + `loader/entries/umf.conf` so the firmware
/// boots the staged kernel referencing the initrd.
fn populate_esp(
    disk_path: &Path,
    esp_start_bytes: u64,
    esp_size_bytes: u64,
    bootloader: Option<&BootloaderArtifact>,
    kernel: &KernelLayout,
    initrd: Option<(&[u8], &str)>,
    architecture: Architecture,
) -> Result<(), DiskBuildError> {
    let file = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let mut view = PartitionView::new(file, esp_start_bytes, esp_size_bytes);
    view.seek(SeekFrom::Start(0))?;
    fatfs::format_volume(
        &mut view,
        FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .volume_label(*ESP_VOLUME_LABEL),
    )?;
    view.seek(SeekFrom::Start(0))?;

    let fs = FileSystem::new(view, FsOptions::new())?;

    {
        let root = fs.root_dir();

        if let Some(artifact) = bootloader {
            let efi = root.create_dir("EFI")?;
            let boot = efi.create_dir("BOOT")?;
            let mut bootx = boot.create_file(architecture.uefi_fallback_filename())?;
            bootx.write_all(&artifact.bytes)?;
            bootx.flush()?;
        }

        let loader_dir = root.create_dir("loader")?;
        let mut loader_conf = loader_dir.create_file("loader.conf")?;
        loader_conf.write_all(DEFAULT_LOADER_CONF.as_bytes())?;
        loader_conf.flush()?;

        let vmlinuz_name = kernel
            .vmlinuz
            .file_name()
            .ok_or_else(|| io::Error::other("kernel vmlinuz path has no filename"))?
            .to_string_lossy()
            .into_owned();

        let mut src = std::fs::File::open(&kernel.vmlinuz)?;
        let mut dst = root.create_file(&vmlinuz_name)?;
        std::io::copy(&mut src, &mut dst)?;
        dst.flush()?;

        let initrd_line = if let Some((initrd_bytes, initrd_name)) = initrd {
            let mut initrd_dst = root.create_file(initrd_name)?;
            initrd_dst.write_all(initrd_bytes)?;
            initrd_dst.flush()?;
            format!("initrd /{initrd_name}\n")
        } else {
            String::new()
        };

        let entries_dir = loader_dir.create_dir("entries")?;
        let mut entry = entries_dir.create_file(LOADER_ENTRY_NAME)?;
        let entry_body = format!(
            "title UMF\nversion {release}\nlinux /{vmlinuz}\n{initrd_line}options \
             root=/dev/vda2 rootfstype=squashfs ro console=ttyS0,115200n8\n",
            release = kernel.release,
            vmlinuz = vmlinuz_name,
        );
        entry.write_all(entry_body.as_bytes())?;
        entry.flush()?;
    }
    fs.unmount()?;
    Ok(())
}

/// `loader/loader.conf` — pick the UMF entry by default with a short
/// countdown. Every VM build emits exactly one boot entry (the kernel from
/// FROM), so the always-with-entry form is the only variant we need.
const DEFAULT_LOADER_CONF: &str = "\
# loader.conf — installed by UMF builder.
default umf
timeout 3
console-mode max
";

// ── ROOTFS partition write ──────────────────────────────────────────────────

fn write_rootfs_partition(
    disk_path: &Path,
    partition_start: u64,
    partition_size: u64,
    staging: &BuildStaging,
) -> Result<(), DiskBuildError> {
    let file = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let mut view = PartitionView::new(file, partition_start, partition_size);
    view.seek(SeekFrom::Start(0))?;
    let report = crate::filesystem::write_squashfs_from_staging(staging, &mut view)?;
    info!(
        files = report.files,
        dirs = report.directories,
        symlinks = report.symlinks,
        skipped = report.skipped_special_nodes,
        "ROOTFS partition populated (squashfs)",
    );
    Ok(())
}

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
    async fn initramfs_skipped_when_entrypoint_is_binary_path() {
        // Unikernel-shaped build: ENTRYPOINT is a binary path, no initramfs.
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
