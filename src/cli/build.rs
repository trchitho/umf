//! `umf build` — end-to-end build of a `.umf` source into either an OCI
//! container artifact or a sparse bootable disk image. The target is inferred
//! from the source: a `FROM` that resolves to a kernel artifact (signalled
//! transitionally by a `BOOTLOADER` directive) is a bootable build; otherwise
//! it's a container.

use std::path::{Path, PathBuf};

use oci_client::Reference;
use thiserror::Error;
use tracing::info;
use umf_builder::disk::{DiskBuildError, DiskBuildOptions, build_vm};
use umf_builder::engine_build::{
    EngineBuildError, EngineBuildOptions, SecretInput, SecretSource, build as engine_build,
};
use umf_builder::host_requirements::{
    MissingRuntimeError, compute_requirements, detect_all_for, verify_requirements_for,
};
use umf_core::architecture::Architecture;
use umf_core::ast::{Ast, Directive, FromSource};
use umf_oci::registry::auth::resolve_auth_for;
use umf_oci::registry::{ImageLayout, RegistryClient, RegistryError};

use crate::cli::MetricsFormat;
use crate::cli::util::{self, CredentialError};

/// Errors surfaced by `umf build`.
#[derive(Debug, Error)]
pub(crate) enum CliBuildError {
    #[error(transparent)]
    Recipe(#[from] util::RecipeResolveError),
    #[error("cannot read {path}: {err}")]
    ReadFile { path: String, err: std::io::Error },
    #[error("parse failed — see diagnostics above")]
    Parse,
    #[error("--tag must be a valid OCI reference: {0}")]
    InvalidTag(String),
    #[error("--secret spec {0:?}: {1}")]
    InvalidSecretSpec(String, String),
    #[error("cannot resolve layout directory: {0}")]
    LayoutDir(String),
    #[error("--tag is required for container builds (got `FROM {0}`)")]
    MissingContainerTag(String),
    #[error("--disk-out is required for VM builds (FIRMWARE present)")]
    MissingDiskOut,
    #[error("--push is only meaningful for container builds")]
    PushOnVm,
    #[error("--secret is only meaningful for container builds")]
    SecretOnVm,
    #[error("--password-stdin requires --username")]
    PasswordStdinWithoutUsername,
    #[error("failed to read password from stdin: {0}")]
    PasswordStdin(std::io::Error),
    #[error("--platform {0:?}: {1}")]
    BadPlatform(String, String),
    #[error("{0}")]
    MissingRuntime(#[from] MissingRuntimeError),
    #[error("registry: {0}")]
    Registry(#[from] RegistryError),
    #[error("build: {0}")]
    EngineBuild(#[from] EngineBuildError),
    #[error("build (vm): {0}")]
    Disk(#[from] DiskBuildError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

impl From<CredentialError> for CliBuildError {
    fn from(err: CredentialError) -> Self {
        match err {
            CredentialError::PasswordStdinWithoutUsername => Self::PasswordStdinWithoutUsername,
            CredentialError::PasswordStdin(e) => Self::PasswordStdin(e),
        }
    }
}

/// Bundled `umf build` flags. Threaded through `run_build` to avoid a
/// many-argument function signature.
pub(crate) struct BuildArgs<'a> {
    pub(crate) path: Option<&'a Path>,
    pub(crate) file: Option<&'a Path>,
    pub(crate) tag: Option<&'a str>,
    pub(crate) platform: Option<String>,
    pub(crate) secret_specs: &'a [String],
    pub(crate) push: bool,
    pub(crate) layout_dir_override: Option<&'a Path>,
    pub(crate) insecure_registry: bool,
    pub(crate) username: Option<&'a str>,
    pub(crate) password_stdin: bool,
    pub(crate) disk_out: Option<&'a Path>,
    pub(crate) bootloader_path: Option<&'a Path>,
    pub(crate) bootloader_ref: Option<&'a str>,
    pub(crate) disk_size: Option<u64>,
    pub(crate) esp_size: Option<u64>,
    pub(crate) rootfs_tarball: Option<&'a Path>,
    pub(crate) rootfs_ref: Option<&'a str>,
    pub(crate) from_kernel_path: Option<&'a Path>,
    pub(crate) from_kernel_ref: Option<&'a str>,
    pub(crate) staging_keep: Option<&'a Path>,
    pub(crate) metrics: MetricsFormat,
    pub(crate) metrics_output: Option<&'a Path>,
}

/// Parse the source, run host preflight, then dispatch to the VM or
/// container build path based on `FIRMWARE` presence.
pub(crate) fn run_build(args: BuildArgs<'_>) -> Result<(), CliBuildError> {
    // Resolve the recipe: explicit -f/--file, an explicit recipe file,
    // or Containerfile/Dockerfile discovery inside a directory (default
    // the current directory). See `util::resolve_recipe`.
    let resolved = util::resolve_recipe(args.path, args.file)?;
    let source =
        std::fs::read_to_string(&resolved.recipe).map_err(|err| CliBuildError::ReadFile {
            path: resolved.recipe.display().to_string(),
            err,
        })?;
    let source_name = resolved.recipe.display().to_string();
    let ast = match umf_parser::parse(&source) {
        Ok(ast) => ast,
        Err(diagnostics) => {
            let mut stderr = std::io::stderr().lock();
            for diag in &diagnostics {
                let _ = umf_parser::diagnostics::report(diag, &mut stderr, &source_name, &source);
            }
            return Err(CliBuildError::Parse);
        }
    };

    // Verify the host carries every runtime this build will exercise
    // *before* we resolve / stage / write anything. Fast feedback when
    // (for VM builds) qemu is missing. Detection uses the target
    // architecture (from --platform when supplied) so cross-arch builds
    // look up `qemu-system-aarch64` not `qemu-system-x86_64`.
    let preflight_architecture = match &args.platform {
        Some(p) => Architecture::from_platform_str(p)
            .map_err(|e| CliBuildError::BadPlatform(p.clone(), e.to_string()))?,
        None => Architecture::host(),
    };
    let required = compute_requirements(&ast);
    let detected = verify_requirements_for(&required, preflight_architecture)?;
    if required.qemu && !detected.kvm_status.is_accessible() {
        eprintln!(
            "warning: /dev/kvm is not accessible ({:?}); VM RUN steps will fall back to \
             slow TCG software emulation",
            detected.kvm_status,
        );
    }

    let layout_dir = match args.layout_dir_override {
        Some(p) => p.to_path_buf(),
        None => util::default_layout_dir().map_err(CliBuildError::LayoutDir)?,
    };
    let layout = ImageLayout::init(&layout_dir)?;
    info!(layout = %layout_dir.display(), "layout ready");

    let rt = tokio::runtime::Runtime::new()?;

    // Record the build in the process registry (visible via `umf ps`).
    // We register here — past parse + host preflight — so user errors
    // before any real work (missing file, parse failure) don't leave a
    // process record; a build that actually starts and then fails does.
    let recipe = resolved
        .recipe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("?")
        .to_string();
    let guard = super::process::RunningGuard::start(
        super::process::ProcessKind::Build,
        args.tag
            .map(str::to_string)
            .unwrap_or_else(|| recipe.clone()),
        format!("build {recipe}"),
        args.tag.map(str::to_string),
        None,
    );
    let result = if is_vm_build(&ast) {
        run_vm_build(&args, &ast, &layout, &layout_dir, &rt)
    } else {
        run_container_build(&args, &ast, &layout, &layout_dir, &resolved.context, &rt)
    };
    match result {
        Ok(()) => {
            guard.exited(0);
            Ok(())
        }
        Err(e) => {
            guard.failed();
            Err(e)
        }
    }
}

/// `true` when the recipe is a bootable build. With `FIRMWARE` removed, this is
/// signalled (best-effort, before `FROM` introspection) by a `BOOTLOADER`
/// directive — the one boot-chain directive the container engine rejects, so
/// its presence reliably marks bootable intent (`ROOTFS` is not a signal; it
/// appears in container recipes too). The builder then confirms by
/// introspecting the resolved `FROM` label. This dispatch is transitional:
/// `build` collapses to a single OCI-emitting path in a follow-up, where the
/// `FROM` label alone decides bootable-OS flavouring; a bootable recipe should
/// carry an explicit `BOOTLOADER` until then.
pub(crate) fn is_vm_build(ast: &Ast) -> bool {
    ast.stages.first().is_some_and(|s| {
        s.directives
            .iter()
            .any(|d| matches!(d, Directive::Bootloader(_)))
    })
}

/// Container-target build path: parse + engine build, optional push,
/// metrics summary.
fn run_container_build(
    args: &BuildArgs<'_>,
    ast: &Ast,
    layout: &ImageLayout,
    layout_dir: &Path,
    context_dir: &Path,
    rt: &tokio::runtime::Runtime,
) -> Result<(), CliBuildError> {
    let tag = args.tag.ok_or_else(|| {
        // First-stage FROM is non-scratch — surface it for context.
        let from = ast
            .stages
            .first()
            .and_then(|s| match &s.from.source {
                FromSource::Reference(r) => Some(r.value.as_str().to_string()),
                FromSource::Scratch => None,
            })
            .unwrap_or_else(|| "<unknown>".to_string());
        CliBuildError::MissingContainerTag(from)
    })?;

    let reference: Reference = tag
        .parse()
        .map_err(|e: oci_client::ParseError| CliBuildError::InvalidTag(e.to_string()))?;

    let secrets = args
        .secret_specs
        .iter()
        .map(|s| parse_secret_spec(s).map_err(|e| CliBuildError::InvalidSecretSpec(s.clone(), e)))
        .collect::<Result<Vec<_>, _>>()?;

    info!(engine = "umf", "container build");
    let engine_options = EngineBuildOptions {
        secrets,
        ..EngineBuildOptions::default()
    };

    // Begin the metrics collector. External timing only in this
    // first slice (`umf-builder::metrics::MetricsLayer` is the
    // tracing-layer-based phase-timing path; wiring it into the
    // already-installed subscriber is its own follow-up).
    let metrics_builder = umf_builder::metrics::BuildMetrics::start();

    let entry = rt.block_on(engine_build(layout, context_dir, ast, tag, &engine_options))?;
    info!(
        manifest = %entry.digest,
        size = entry.size,
        "image registered in layout",
    );
    println!("Built {tag} -> {digest}", digest = entry.digest);

    let pushed_bytes = if args.push {
        let client = util::registry_client_for(&reference, args.insecure_registry);
        info!(reference = %tag, "pushing to registry");
        let override_ = util::credential_override(args.username, args.password_stdin)?;
        let auth = resolve_auth_for(Some(reference.registry()), &override_);
        rt.block_on(client.push(&reference, tag, layout, &auth))?;
        println!("Pushed {tag}");
        // Push byte total comes from the manifest's layer + config
        // sizes — that's what crossed the wire. Computed below
        // alongside the layer-stats finalisation.
        Some(0i64) // sentinel; filled in by layer-byte computation
    } else {
        println!(
            "Layout: {layout}\n(use --push to upload to the registry implied by --tag)",
            layout = layout_dir.display(),
        );
        None
    };

    // Read the just-emitted manifest to derive layer count + total
    // bytes for the metrics summary. Best-effort — a malformed
    // manifest here would already have failed the build above; this
    // is purely informational.
    let (layer_count, total_bytes) = read_layer_stats(layout, &entry.digest).unwrap_or((0, 0));
    let pushed_bytes = pushed_bytes.map(|_| total_bytes);

    let metrics = metrics_builder.finish_with_image(layer_count, total_bytes, pushed_bytes);
    emit_metrics_report(&metrics, args.metrics, args.metrics_output);

    Ok(())
}

/// Read the on-disk manifest for `ref_digest` and return
/// `(layer_count, total_compressed_bytes)`. Used for the metrics
/// summary; returns `None` when the manifest can't be parsed (a
/// soft failure — the build itself already succeeded).
fn read_layer_stats(layout: &ImageLayout, ref_digest: &str) -> Option<(usize, i64)> {
    let bytes = layout.read_blob(ref_digest).ok()?;
    // The "ref entry digest" could point at either an image manifest
    // or an image index. For the metrics summary we just need the
    // top-level layer count + sum-of-sizes; for an index we approximate
    // by summing the per-child sizes (close enough for a "compressed
    // bytes" line).
    let parsed: oci_client::manifest::OciManifest = serde_json::from_slice(&bytes).ok()?;
    match parsed {
        oci_client::manifest::OciManifest::Image(m) => {
            let total: i64 = m.layers.iter().map(|l| l.size).sum();
            Some((m.layers.len(), total))
        }
        oci_client::manifest::OciManifest::ImageIndex(index) => {
            // Summed child manifest sizes; not the layer-bytes per se
            // but the closest "total payload" the index represents.
            let total: i64 = index.manifests.iter().map(|m| m.size).sum();
            Some((index.manifests.len(), total))
        }
    }
}

/// Format `metrics` per `format` and write it to stderr (and to
/// `output_path` when present). `MetricsFormat::None` suppresses
/// the report entirely.
fn emit_metrics_report(
    metrics: &umf_builder::metrics::BuildMetrics,
    format: MetricsFormat,
    output_path: Option<&Path>,
) {
    let rendered = match format {
        MetricsFormat::None => return,
        MetricsFormat::Text => metrics.render_text(),
        MetricsFormat::Json => match serde_json::to_string_pretty(metrics) {
            Ok(json) => format!("{json}\n"),
            Err(err) => {
                eprintln!("warning: failed to serialise metrics as JSON: {err}");
                return;
            }
        },
    };
    eprint!("{rendered}");
    if let Some(path) = output_path
        && let Err(err) = std::fs::write(path, &rendered)
    {
        eprintln!(
            "warning: failed to write metrics to {}: {err}",
            path.display(),
        );
    }
}

/// VM-target build path: resolve firmware / bootloader / rootfs /
/// kernel and emit a sparse raw disk image.
fn run_vm_build(
    args: &BuildArgs<'_>,
    ast: &Ast,
    layout: &ImageLayout,
    _layout_dir: &Path,
    rt: &tokio::runtime::Runtime,
) -> Result<(), CliBuildError> {
    let disk_out = args.disk_out.ok_or(CliBuildError::MissingDiskOut)?;

    // Container-only flags — VM target doesn't get a manifest to push,
    // and secrets are container-engine specific (the VM target's RUN
    // backend is qemu, which is wired separately).
    if args.push {
        return Err(CliBuildError::PushOnVm);
    }
    if !args.secret_specs.is_empty() {
        return Err(CliBuildError::SecretOnVm);
    }
    let architecture = match &args.platform {
        Some(p) => Architecture::from_platform_str(p)
            .map_err(|e| CliBuildError::BadPlatform(p.clone(), e.to_string()))?,
        None => Architecture::host(),
    };

    let mut options = DiskBuildOptions::default();
    if let Some(p) = args.bootloader_path {
        options.bootloader_path_override = Some(p.to_path_buf());
    }
    if let Some(r) = args.bootloader_ref {
        options.bootloader_registry_ref = Some(r.to_string());
    }
    if let Some(s) = args.disk_size {
        options.disk_size_bytes = s;
    }
    if let Some(s) = args.esp_size {
        options.esp_size_bytes = s;
    }
    if let Some(p) = args.rootfs_tarball {
        options.rootfs_path_override = Some(p.to_path_buf());
    }
    if let Some(r) = args.rootfs_ref {
        options.rootfs_registry_ref = Some(r.to_string());
    }
    if let Some(p) = args.from_kernel_path {
        options.from_kernel_path_override = Some(p.to_path_buf());
    }
    if let Some(r) = args.from_kernel_ref {
        options.from_kernel_registry_ref = Some(r.to_string());
    }
    if let Some(p) = args.staging_keep {
        options.staging_keep_path = Some(p.to_path_buf());
    }
    options.architecture = architecture;
    let detected = detect_all_for(architecture);
    options.qemu_path = detected.qemu_path.clone();
    options.kvm_available = detected.kvm_status.is_accessible();

    // Spin up a registry client whenever any registry-shaped lookup is
    // configured. The FROM kernel resolver will use this for the OCI pull
    // unless `--from-kernel-path` short-circuits it.
    let registry = (args.bootloader_ref.is_some()
        || args.rootfs_ref.is_some()
        || args.from_kernel_ref.is_some())
    .then(RegistryClient::new);

    info!(disk = %disk_out.display(), "building VM disk image");
    let out = rt.block_on(build_vm(ast, layout, registry.as_ref(), disk_out, &options))?;

    let bootloader_descr = out
        .bootloader_source
        .as_ref()
        .map(|s| format!("{s:?}"))
        .unwrap_or_else(|| "<none>".to_string());
    let rootfs_descr = out
        .rootfs_source
        .as_ref()
        .map(|s| format!("{s:?}"))
        .unwrap_or_else(|| "<none>".to_string());
    let kernel_descr = format!(
        "{:?} (release {})",
        out.kernel_source, out.kernel_layout.release
    );
    let staging_descr = out
        .staging_path
        .as_ref()
        .map(|p| format!("{}", p.display()))
        .unwrap_or_else(|| "<dropped>".to_string());
    println!(
        "Built bootable disk: {disk}\n  \
         size: {size} bytes\n  \
         ESP: {esp_start}..+{esp_size}\n  \
         bootloader: {bl:?} ({bsrc})\n  \
         rootfs: {rsrc}\n  \
         kernel: {ksrc}\n  \
         staging: {staging}",
        disk = out.disk_path.display(),
        size = out.disk_size_bytes,
        esp_start = out.esp_start_bytes,
        esp_size = out.esp_size_bytes,
        bl = out.bootloader,
        bsrc = bootloader_descr,
        rsrc = rootfs_descr,
        ksrc = kernel_descr,
        staging = staging_descr,
    );
    Ok(())
}

/// Parse a `--secret id=<id>,src=<path>` / `id=<id>,env=<NAME>` spec
/// string. Mirrors BuildKit's CLI shape.
fn parse_secret_spec(spec: &str) -> Result<SecretInput, String> {
    let mut id: Option<String> = None;
    let mut src: Option<PathBuf> = None;
    let mut env: Option<String> = None;
    for pair in spec.split(',') {
        let (k, v) = pair
            .split_once('=')
            .ok_or_else(|| format!("missing `=` in `{pair}`"))?;
        match k {
            "id" => id = Some(v.to_string()),
            "src" => src = Some(PathBuf::from(v)),
            "env" => env = Some(v.to_string()),
            other => return Err(format!("unknown key {other:?} (expected id, src, env)")),
        }
    }
    let id = id.ok_or_else(|| "missing id=<id>".to_string())?;
    let source = match (src, env) {
        (Some(p), None) => SecretSource::File(p),
        (None, Some(name)) => SecretSource::Env { name },
        (Some(_), Some(_)) => return Err("specify exactly one of src= or env=".to_string()),
        (None, None) => return Err("specify src=<path> or env=<NAME>".to_string()),
    };
    Ok(SecretInput { id, source })
}
