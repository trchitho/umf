//! Bootable-OS target — assemble a bootable build's staging tree and emit it as
//! a plain layered OCI image.
//!
//! [`build_vm`] resolves the boot chain (FROM kernel, plus any
//! `ADD --from=<image>` userland), builds the L1+L2 staging tree (userland
//! unpack, kernel install, RUN steps in micro-VMs, runtime config), generates
//! the initramfs when `ENTRYPOINT` selects an init system,
//! then emits a single-layer OCI image carrying the boot-manifest labels
//! (`org.imagilux.umf.*`) that fully describe the projection. The image is
//! `type=bootable`: no disk is produced here — `umf compile` projects one on
//! demand (GPT / ESP / UKI / squashfs), and the disk is never an artifact.
//!
//! The AST shape [`build_vm`] expects: a single stage whose `FROM` resolves to
//! a kernel artifact (`org.imagilux.umf.type=kernel`) — that label is what
//! marks the build bootable. FROM is the kernel source — there is no `KERNEL`
//! directive. The initramfs is generated implicitly for init-system
//! ENTRYPOINTs; a binary-path ENTRYPOINT (appliance) skips it.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use oci_client::manifest::ImageIndexEntry;
use thiserror::Error;
use tracing::{debug, info, warn};
use umf_core::architecture::Architecture;
use umf_core::ast::{AddSource, Ast, Directive, EntrypointInit, FromSource};
use umf_core::l0::L0Kind;
use umf_core::label;

use crate::initrd::{InitrdError, InitrdReport, generate_initramfs};
use crate::kernel::{KernelLayout, KernelLayoutError, detect_kernel_layout};
use crate::resolver::{
    AddProvenance, AddResolveError, FromKernelProvenance, FromKernelResolveError, resolve_add,
    resolve_from_kernel,
};
use crate::runtime_config::{RuntimeConfigError, RuntimeConfigReport, apply_runtime_config};
use crate::vm_runner::RunStepResult;
use umf_oci::image::{ContainerConfig, ImageConfig, LayerSource, emit_image};
use umf_oci::registry::{ImageLayout, RegistryClient};
use umf_oci::staging::{BuildStaging, StagingError};

mod run;
mod validate;

use run::run_all_run_directives;
use validate::{check_unwired_directives, pick_entrypoint, pick_flavor, validate_ast_for_vm};

// ── Constants ───────────────────────────────────────────────────────────────

/// Mount tag the host advertises for the 9p staging-dir share to VM RUN
/// guests. Mirrored in the run-flavour initramfs's mount command.
pub(crate) const MOUNT_TAG_STAGING: &str = "umfstage";

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by the bootable-image builder ([`build_vm`]).
#[derive(Debug, Error)]
pub enum DiskBuildError {
    /// AST has zero stages — degenerate input. The parser doesn't produce
    /// this, but a directly-constructed AST might.
    #[error("empty AST: no stages to build")]
    EmptyAst,

    /// The bootable target only supports single-stage builds in this release.
    /// Multi-stage bootable builds (where one stage's output is consumed by the
    /// next via `ADD --from=`) are deferred.
    #[error(
        "bootable target currently supports single-stage builds only (got {0} stages); \
         multi-stage bootable support lands in a follow-up"
    )]
    MultiStageNotSupported(usize),

    /// Bootable builds require `FROM` to resolve to a kernel artifact —
    /// `FROM scratch` has no kernel source and is rejected.
    #[error(
        "bootable build requires FROM to resolve to a kernel artifact \
         (got `FROM scratch` — no kernel source)"
    )]
    VmRequiresKernelFromRef,

    /// A directive that isn't yet wired into the bootable target was
    /// encountered. ADD / SHELL / USER / WORKDIR are deferred to follow-ups;
    /// this error makes the situation visible rather than silently dropping
    /// the directive.
    #[error("{directive} is not wired into the bootable target yet ({hint})")]
    DirectiveNotWired {
        /// The directive name that was rejected.
        directive: &'static str,
        /// Which follow-up issue will land it.
        hint: &'static str,
    },

    /// `ADD --from=<image>` resolution failed (registry and cache both missed).
    #[error("ADD --from resolution: {0}")]
    AddResolve(#[from] AddResolveError),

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

    /// OCI image emission (layer blobs, config, manifest, index) failed.
    #[error("oci image emission: {0}")]
    Oci(#[from] umf_oci::registry::RegistryError),

    /// I/O error from the staging / image layer.
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
}

// ── Options + result ────────────────────────────────────────────────────────

/// Configuration for [`build_vm`].
///
/// All fields default to "no override"; pass `&DiskBuildOptions::default()` for
/// the conventional bootable build (every component resolved from the registry).
/// Disk geometry is no longer here — a disk is a `umf compile` projection.
#[derive(Debug, Clone)]
pub struct DiskBuildOptions {
    /// Explicit path to a userland tarball (gzipped or plain) on the host.
    /// Short-circuits the `ADD --from=<image>` resolver chain for the first
    /// such directive — primarily a test seam.
    pub rootfs_path_override: Option<PathBuf>,
    /// Registry reference to try when resolving the `ADD --from=<image>`
    /// userland, e.g. `"registry.example.com/library/alpine:3.21.0"`. `None`
    /// skips the registry step of the chain (cache still runs).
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
    /// CPU architecture the bootable image targets. Recorded in the image
    /// config (the OCI `architecture` field) and selects the QEMU binary
    /// name for VM RUN steps; the projector (`umf compile`) reads it back to
    /// pick the UEFI fallback filename and bootloader binary at projection
    /// time. Defaults to [`Architecture::host`].
    pub architecture: Architecture,
}

impl Default for DiskBuildOptions {
    fn default() -> Self {
        Self {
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

/// Description of a successfully built bootable-OS image.
///
/// `build` emits a plain layered OCI image (`type=bootable`) carrying the
/// rootfs, the embedded kernel, the generated initramfs, and the boot-manifest
/// labels. There is no disk here — a disk is a *projection*, produced on demand
/// by `umf compile` and never an OCI artifact.
#[derive(Debug, Clone)]
pub struct BootableBuildOutput {
    /// The emitted image's `index.json` entry (digest + ref-name annotation) —
    /// immediately consumable by `push` or external tooling.
    pub image: ImageIndexEntry,
    /// Boot-packaging flavor recorded in the boot manifest (`systemd-boot` /
    /// `uki`), from the `LABEL org.imagilux.umf.flavor` or the default. The
    /// projector reads it back to install the bootloader (or assemble a UKI).
    pub flavor: String,
    /// Where each `ADD --from=<image>` userland came from, in directive order
    /// (empty when the build adds no external image).
    pub add_sources: Vec<AddProvenance>,
    /// Where the FROM kernel artifact came from. Always present on a
    /// successful bootable build — the kernel is mandatory.
    pub kernel_source: FromKernelProvenance,
    /// Kernel layout in staging — release identifier + on-disk paths for
    /// `vmlinuz` and the modules tree (consumers: initramfs generator, the
    /// boot manifest).
    pub kernel_layout: KernelLayout,
    /// Summary of the generated initramfs. `None` for an appliance (binary
    /// ENTRYPOINT) or `none`; populated when ENTRYPOINT selects an init
    /// system (`systemd` / `openrc`).
    pub initrd_report: Option<InitrdReport>,
    /// Summary of the runtime-config directives that wrote into staging
    /// (HOSTNAME / LOCALE / TIMEZONE / EXPOSE / ENABLE / DISABLE). `None`
    /// when no staging tree was created (no ROOTFS / KERNEL).
    pub runtime_config: Option<RuntimeConfigReport>,
    /// One report per `RUN` directive in the AST, in source order. Empty
    /// when no RUN steps were executed.
    pub run_step_reports: Vec<RunStepResult>,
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
        // Shell form has no exec-array structure to split on — it is a single
        // binary path. Whitespace-splitting it would corrupt a path that
        // legitimately contains spaces (`/opt/my app/run`), so the whole
        // string is the binary (no args). Use the exec form for argv.
        EntrypointInit::Path(s) => vec![s.value.clone()],
        EntrypointInit::Exec(v) => v.iter().map(|s| s.value.clone()).collect(),
        EntrypointInit::Systemd | EntrypointInit::OpenRc | EntrypointInit::None => return None,
    };
    let (binary, args) = argv.split_first()?;
    // The kernel cmdline tokenizer honours double quotes, so a binary path or
    // arg containing whitespace must be quoted to survive tokenization
    // (`init="/opt/my app/run"`).
    let mut frag = format!(" init={}", quote_cmdline_token(binary));
    if !args.is_empty() {
        // Everything after `--` on the kernel cmdline is handed to init as
        // its argv.
        frag.push_str(" --");
        for arg in args {
            frag.push(' ');
            frag.push_str(&quote_cmdline_token(arg));
        }
    }
    Some(frag)
}

/// Quote a kernel-cmdline token in double quotes when it contains whitespace
/// (the kernel's cmdline tokenizer honours double quotes), escaping any inner
/// `"`. Whitespace-free tokens pass through unchanged.
fn quote_cmdline_token(token: &str) -> String {
    if token.bytes().any(|b| b.is_ascii_whitespace()) {
        format!("\"{}\"", token.replace('"', "\\\""))
    } else {
        token.to_string()
    }
}

/// Build the bootable target — emit a single-layer `type=bootable` OCI image at
/// `tag`, carrying the assembled rootfs (ROOTFS + embedded kernel + generated
/// initramfs) and the `org.imagilux.umf.*` boot-manifest labels that fully
/// describe the projection. No disk is written here — `umf compile` projects a
/// disk from the image on demand, and the disk is never an OCI artifact.
///
/// `layout` is the on-disk OCI image-layout cache (consulted by FROM-kernel /
/// ROOTFS resolution for already-pulled artifacts, the destination for any
/// registry pull triggered by resolution, and where the emitted image is
/// written). `registry` is optional — when present, resolution may pull a
/// missing artifact from a remote registry; when `None`, only the cache and
/// host fallbacks are consulted.
///
/// On success a [`BootableBuildOutput`] describes the emitted image (its
/// `index.json` entry, the resolved boot chain, and the build reports).
#[tracing::instrument(
    level = "info",
    name = "umf.build.bootable",
    skip(ast, layout, registry, options),
    fields(reference = %tag)
)]
pub async fn build_vm(
    ast: &Ast,
    layout: &ImageLayout,
    registry: Option<&RegistryClient>,
    tag: &str,
    options: &DiskBuildOptions,
) -> Result<BootableBuildOutput, DiskBuildError> {
    let stage = validate_ast_for_vm(ast)?;
    let (flavor, flavor_defaulted) = pick_flavor(stage);
    let flavor = flavor.to_string();
    let entrypoint_init = pick_entrypoint(stage)
        .cloned()
        .unwrap_or(EntrypointInit::Systemd);
    check_unwired_directives(stage)?;
    if flavor_defaulted {
        warn!(
            reference = %tag,
            "no `LABEL org.imagilux.umf.flavor` set; defaulting to `systemd-boot` (classic). \
             Set it to `systemd-boot` or `uki` to be explicit."
        );
    }

    // FROM is the kernel artifact for bootable builds; `validate_ast_for_vm`
    // has already rejected the `FROM scratch` case.
    let from_kernel_ref = match &stage.from.source {
        FromSource::Reference(s) => s.value.as_str().to_string(),
        FromSource::Scratch => unreachable!("validate_ast_for_vm rejects FROM scratch"),
    };

    info!(
        reference = %tag,
        from_kernel = %from_kernel_ref,
        flavor = %flavor,
        "building bootable-OS image",
    );

    // The flavor is recorded in the boot manifest (below); resolving and
    // installing the bootloader onto the ESP (or assembling a UKI) is the
    // projector's job (`umf compile`), not the builder's — `build` stays
    // pure-OCI.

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
    //   1. `ADD --from=<image>` userland layers (L1, optional), in directive
    //      order — the rootfs(es). A build with no such directive (e.g. an
    //      appliance) skips this.
    //   2. FROM kernel layers (L2, mandatory — vmlinuz + modules).
    let mut staging = BuildStaging::new()?;
    let mut add_sources = Vec::new();
    // The test-seam override (no CLI flag) applies to the first `ADD <oci-ref>`.
    let mut override_path = options.rootfs_path_override.as_deref();
    for directive in &stage.directives {
        let Directive::Add(add) = directive else {
            continue;
        };
        // The userland is laid down by `ADD <oci-ref> /` (the rootfs). Resolve
        // the image through the registry → cache chain and unpack its layers.
        let AddSource::Oci(image_ref) = &add.source else {
            continue;
        };
        let art = resolve_add(
            image_ref.value.as_str(),
            options.architecture,
            registry,
            layout,
            override_path.take(),
            options.rootfs_registry_ref.as_deref(),
        )
        .await?;
        for layer in &art.layers {
            staging.unpack_tarball(layer)?;
        }
        add_sources.push(art.provenance.clone());
    }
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
    // (systemd / openrc). Binary-path or `none` ENTRYPOINTs skip it. The
    // generated image is written into the staging tree (`/boot`) so it ships in
    // the OCI layer; `umf compile` copies it onto the ESP at projection time.
    let initrd_report = if entrypoint_init.is_init_system() {
        let (bytes, report) = generate_initramfs(&staging, &kernel_layout)?;
        let dst = staging.path().join("boot").join(&report.filename);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dst, &bytes)?;
        Some(report)
    } else {
        debug!(
            ?entrypoint_init,
            "initramfs: skipped (ENTRYPOINT is not an init system)"
        );
        None
    };

    // Appliance shape: a binary ENTRYPOINT becomes the kernel's `init=`, so it
    // runs as PID 1 directly (no init system, no initramfs). Empty for
    // init-system builds, leaving the cmdline unchanged.
    let extra_cmdline = appliance_init_cmdline(&entrypoint_init).unwrap_or_default();

    // Boot manifest: `org.imagilux.umf.*` labels that fully describe the
    // projection, so `umf compile` can shape a disk from the image alone — no
    // recipe, no second resolution. The disk itself is never an artifact.
    let mut labels = BTreeMap::new();
    labels.insert(
        label::ENTRYPOINT.to_string(),
        entrypoint_label(&entrypoint_init),
    );
    labels.insert(
        label::KERNEL_RELEASE.to_string(),
        kernel_layout.release.clone(),
    );
    labels.insert(
        label::KERNEL_VMLINUZ.to_string(),
        rootfs_path(&kernel_layout.vmlinuz, staging.path()),
    );
    let cmdline = extra_cmdline.trim();
    if !cmdline.is_empty() {
        labels.insert(label::KERNEL_CMDLINE.to_string(), cmdline.to_string());
    }
    if let Some(report) = &initrd_report {
        labels.insert(
            label::INITRAMFS.to_string(),
            format!("/boot/{}", report.filename),
        );
    }
    labels.insert(label::ROOTFS_FS.to_string(), "squashfs".to_string());
    labels.insert(label::FLAVOR.to_string(), flavor.clone());

    // Emit the bootable-OS image: the whole staging tree (rootfs + embedded
    // kernel + initramfs) as one layer, carrying the boot manifest. `type=
    // bootable` — projectable to a disk by `umf compile`, and a valid `FROM`.
    let layer = LayerSource::from_directory(staging.path())?;
    let config = ImageConfig {
        architecture: options.architecture.oci_arch_string().to_string(),
        os: "linux".to_string(),
        umf_type: L0Kind::Bootable,
        container: ContainerConfig {
            labels,
            ..ContainerConfig::default()
        },
        ..ImageConfig::default()
    };
    let image = emit_image(layout, &[layer], &config, tag)?;
    info!(reference = %tag, digest = %image.digest, "built bootable-OS image");

    let staging_path = match &options.staging_keep_path {
        Some(target) => Some(persist_staging(staging, target)?),
        None => None,
    };

    Ok(BootableBuildOutput {
        image,
        flavor,
        add_sources,
        kernel_source,
        kernel_layout,
        initrd_report,
        runtime_config: runtime_config_report,
        run_step_reports,
        staging_path,
    })
}

/// In-image absolute path of `abs`, computed relative to the rootfs `root`
/// (staging `/tmp/x/boot/vmlinuz-7.0` under root `/tmp/x` → `/boot/vmlinuz-7.0`).
/// Recorded in the boot manifest so the projector locates the kernel without a
/// second filesystem walk.
fn rootfs_path(abs: &Path, root: &Path) -> String {
    let rel = abs.strip_prefix(root).unwrap_or(abs);
    format!("/{}", rel.display())
}

/// Boot-manifest `entrypoint` value: the init-system name, `appliance` for a
/// binary ENTRYPOINT (runs as PID 1), or `none`.
fn entrypoint_label(init: &EntrypointInit) -> String {
    match init {
        EntrypointInit::Systemd => "systemd",
        EntrypointInit::OpenRc => "openrc",
        EntrypointInit::Path(_) | EntrypointInit::Exec(_) => "appliance",
        EntrypointInit::None => "none",
    }
    .to_string()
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
    use crate::introspect::introspect;
    use std::fs;
    use tempfile::tempdir;
    use umf_parser::parse;

    /// Kernel-shaped tarball: `boot/vmlinuz-<release>` (content
    /// `fake-kernel-image`) + a module under `lib/modules/<release>/`. The
    /// bootable build's FROM kernel source.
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

    /// Minimal rootfs tarball — a couple of files so ROOTFS layering is
    /// observable in the assembled staging tree.
    fn synthetic_rootfs_tarball() -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut bytes);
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
        bytes
    }

    fn options_with_overrides(dir: &Path, release: &str) -> DiskBuildOptions {
        let kernel = dir.join("fake-kernel.tar");
        fs::write(&kernel, synthetic_kernel_tarball(release)).expect("seed kernel");
        DiskBuildOptions {
            from_kernel_path_override: Some(kernel),
            ..DiskBuildOptions::default()
        }
    }

    /// Source used by the "minimal" tests below. ENTRYPOINT is a binary path
    /// (appliance), so initramfs generation is skipped (no rootfs to feed it).
    const VM_SOURCE: &str = "FROM imagilux/kernel-linux:7.0\nLABEL org.imagilux.umf.flavor=systemd-boot\nENTRYPOINT /myapp\n";

    #[tokio::test]
    async fn rejects_unwired_directive() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse("FROM imagilux/kernel-linux:7.0\nADD ./foo /bar\n").expect("parse");
        let err = build_vm(
            &ast,
            &layout,
            None,
            "example.invalid/bootable:unwired",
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
    async fn builds_minimal_bootable_image() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let ast = parse(VM_SOURCE).expect("parse");
        let tag = "example.invalid/bootable:minimal";

        let staging_keep = dir.path().join("kept");
        let opts = DiskBuildOptions {
            staging_keep_path: Some(staging_keep),
            ..options_with_overrides(dir.path(), "7.0")
        };

        let out = build_vm(&ast, &layout, None, tag, &opts)
            .await
            .expect("build_vm");

        // The emitted artifact is a plain OCI image — there is no disk.
        assert!(!out.image.digest.is_empty());

        // It is `type=bootable` and carries the boot manifest.
        let profile = introspect(&layout, tag).expect("introspect");
        assert_eq!(profile.kind, L0Kind::Bootable);
        assert_eq!(
            profile.labels.get(label::ENTRYPOINT).map(String::as_str),
            Some("appliance"),
            "a binary ENTRYPOINT is the appliance shape"
        );
        assert_eq!(
            profile
                .labels
                .get(label::KERNEL_RELEASE)
                .map(String::as_str),
            Some("7.0")
        );
        assert_eq!(
            profile
                .labels
                .get(label::KERNEL_VMLINUZ)
                .map(String::as_str),
            Some("/boot/vmlinuz-7.0")
        );
        assert_eq!(
            profile.labels.get(label::FLAVOR).map(String::as_str),
            Some("systemd-boot")
        );

        // The embedded kernel landed in the image rootfs.
        let kept = out.staging_path.expect("staging persisted");
        assert_eq!(
            fs::read(kept.join("boot/vmlinuz-7.0")).expect("vmlinuz in rootfs"),
            b"fake-kernel-image"
        );
    }

    #[tokio::test]
    async fn rootfs_and_from_kernel_layer_into_shared_staging() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let release = "7.0";
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             LABEL org.imagilux.umf.flavor=systemd-boot\n\
             ADD alpine:3.21.0 /\n\
             ENTRYPOINT systemd\n",
        )
        .expect("parse");

        let rootfs_tarball = dir.path().join("rootfs.tar");
        fs::write(&rootfs_tarball, synthetic_rootfs_tarball()).expect("seed rootfs");
        let kernel_tarball = dir.path().join("kernel.tar");
        fs::write(&kernel_tarball, synthetic_kernel_tarball(release)).expect("seed kernel");

        let staging_keep = dir.path().join("kept");
        let opts = DiskBuildOptions {
            rootfs_path_override: Some(rootfs_tarball.clone()),
            from_kernel_path_override: Some(kernel_tarball),
            staging_keep_path: Some(staging_keep),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(
            &ast,
            &layout,
            None,
            "example.invalid/bootable:staging",
            &opts,
        )
        .await
        .expect("build_vm");

        match out.add_sources.as_slice() {
            [crate::resolver::AddProvenance::Override(p)] => {
                assert_eq!(p, &rootfs_tarball)
            }
            other => panic!("expected one AddProvenance::Override, got {other:?}"),
        }
        match out.kernel_source {
            crate::resolver::FromKernelProvenance::Override(_) => {}
            other => panic!("expected FromKernelProvenance::Override, got {other:?}"),
        }
        assert_eq!(out.kernel_layout.release, release);

        // ADD --from userland (L1) + FROM kernel (L2) unioned into one staging tree — the
        // single layer the bootable image ships.
        let kept = out.staging_path.expect("staging persisted");
        assert!(kept.join("etc/os-release").is_file());
        assert!(kept.join(format!("boot/vmlinuz-{release}")).is_file());
        assert!(
            kept.join(format!("lib/modules/{release}/kernel/fs/ext4.ko"))
                .is_file(),
        );
    }

    #[tokio::test]
    async fn initramfs_in_rootfs_when_entrypoint_is_init_system() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("layout");
        let release = "7.0";
        // ENTRYPOINT systemd → initramfs generation runs; the image ships it in
        // /boot and records its path in the boot manifest.
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             LABEL org.imagilux.umf.flavor=systemd-boot\n\
             ADD alpine:3.21.0 /\n\
             ENTRYPOINT systemd\n",
        )
        .expect("parse");

        let rootfs_tarball = dir.path().join("rootfs.tar");
        fs::write(&rootfs_tarball, synthetic_rootfs_tarball()).expect("seed rootfs");

        // Kernel tarball with a squashfs module so the initramfs generator has
        // at least one module to bundle.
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
        fs::write(&kernel_tarball, &kernel_bytes).expect("seed kernel");

        let tag = "example.invalid/bootable:initramfs";
        let staging_keep = dir.path().join("kept");
        let opts = DiskBuildOptions {
            rootfs_path_override: Some(rootfs_tarball),
            from_kernel_path_override: Some(kernel_tarball),
            staging_keep_path: Some(staging_keep),
            ..DiskBuildOptions::default()
        };

        let out = build_vm(&ast, &layout, None, tag, &opts)
            .await
            .expect("build_vm");

        let report = out.initrd_report.expect("initrd_report present");
        assert_eq!(report.filename, format!("initramfs-{release}.img"));
        assert!(report.modules_count >= 1, "report: {report:?}");

        // The initramfs ships in the image rootfs at /boot/<filename>…
        let kept = out.staging_path.expect("staging persisted");
        let initrd =
            fs::read(kept.join("boot").join(&report.filename)).expect("initramfs in rootfs");
        assert_eq!(&initrd[..2], &[0x1f, 0x8b], "initramfs not gzip");

        // …and the boot manifest points at it.
        let profile = introspect(&layout, tag).expect("introspect");
        let want_initramfs = format!("/boot/{}", report.filename);
        assert_eq!(
            profile.labels.get(label::INITRAMFS).map(String::as_str),
            Some(want_initramfs.as_str())
        );
        assert_eq!(
            profile.labels.get(label::ENTRYPOINT).map(String::as_str),
            Some("systemd")
        );
    }

    // ── appliance_init_cmdline (pure helper) ────────────────────────────
    fn sp(s: &str) -> umf_core::ast::Spanned<String> {
        umf_core::ast::Spanned::new(s.to_string(), umf_core::ast::Span::new(0, 0))
    }

    #[test]
    fn appliance_cmdline_path_form() {
        // Shell form is a single binary path — never whitespace-split into
        // argv (that would corrupt a path containing spaces, see below).
        assert_eq!(
            appliance_init_cmdline(&EntrypointInit::Path(sp("/myapp"))),
            Some(" init=/myapp".to_string())
        );
    }

    #[test]
    fn appliance_cmdline_path_form_preserves_spaces_in_binary_path() {
        // Regression (#197): a shell-form binary path containing spaces must
        // stay one token — quoted so the kernel cmdline tokenizer keeps it
        // intact — not split into `init=/opt/my -- app/run`.
        assert_eq!(
            appliance_init_cmdline(&EntrypointInit::Path(sp("/opt/my app/run"))),
            Some(" init=\"/opt/my app/run\"".to_string())
        );
    }

    #[test]
    fn appliance_cmdline_exec_form_quotes_whitespace_args() {
        let argv = vec![sp("/usr/sbin/nginx"), sp("-g"), sp("daemon off;")];
        assert_eq!(
            appliance_init_cmdline(&EntrypointInit::Exec(argv)),
            Some(" init=/usr/sbin/nginx -- -g \"daemon off;\"".to_string())
        );
    }

    #[test]
    fn appliance_cmdline_none_for_init_systems_and_none() {
        assert_eq!(appliance_init_cmdline(&EntrypointInit::Systemd), None);
        assert_eq!(appliance_init_cmdline(&EntrypointInit::OpenRc), None);
        assert_eq!(appliance_init_cmdline(&EntrypointInit::None), None);
    }
}
