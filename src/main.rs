//! `umf` CLI — entrypoint for the Universal Machine Format reference implementation.
//!
//! Subcommands wire `umf-parser` (source → AST) and `umf-builder` (AST → OCI
//! artifacts):
//!
//! * `umf parse` — exercises the full lexer + grammar + validation pipeline
//!   and renders diagnostics via ariadne. Default output is a human-readable
//!   table summary (see [`render`]); `--format=json` emits the AST as JSON
//!   for tooling; `--format=debug` emits the Rust `Debug` representation.
//! * `umf build` — end-to-end build for the container target. Parses the
//!   source, hands the AST to `umf_builder::stage::build_multi_stage`, leaves
//!   the resulting image both in the OCI layout under the supplied tag and in
//!   the container runtime's image store (so `docker run <tag>` works
//!   without an extra load step). `--push` ships the layout's image to the
//!   registry implied by the tag.
//! * `umf inspect` — placeholder until #8's introspect helper gets a CLI
//!   surface (next iteration).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use oci_client::Reference;
use oci_client::client::{ClientConfig, ClientProtocol};
use thiserror::Error;
use tracing::info;
use tracing_subscriber::EnvFilter;
use umf_builder::disk::{DiskBuildError, DiskBuildOptions, build_vm};
use umf_builder::engine_build::{EngineBuildError, EngineBuildOptions, build_single_stage};
use umf_builder::host_requirements::{
    DetectedRuntimes, KvmStatus, MissingRuntimeError, compute_requirements, detect_all,
    detect_all_for, verify_requirements, verify_requirements_for,
};
use umf_builder::runner::{ContainerRunner, RunnerError};
use umf_builder::stage::{
    BuildError, BuilderOptions, SecretInput, SecretSource, build_multi_stage,
};
use umf_core::architecture::Architecture;
use umf_core::ast::{Ast, Directive, FromSource};
use umf_oci::registry::auth::{CredentialOverride, resolve_auth_for};
use umf_oci::registry::{ImageLayout, RegistryClient, RegistryError};

mod render;

/// Universal Machine Format command-line interface.
#[derive(Debug, Parser)]
#[command(name = "umf", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
// `Build` carries a dozen optional fields (container + VM target). The
// resulting variant size dwarfs `Parse` / `Inspect`, but the enum lives for
// a fraction of a second per process — boxing would just add ceremony.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Parse a UMF source file and print the AST.
    Parse {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Output format for the parsed AST.
        ///
        /// `table` (default): human-readable column summary, one row per
        /// directive. `json`: machine-readable AST including spans, for
        /// tooling. `debug`: Rust `Debug` representation — verbose, mostly
        /// useful when debugging the parser itself.
        #[arg(long, value_enum, default_value_t = ParseFormat::Table)]
        format: ParseFormat,
    },
    /// Build a UMF source file into an OCI artifact (container target) or a
    /// sparse disk image (VM target). The target is inferred from the source:
    /// presence of `FIRMWARE` selects the VM target (FROM resolves to a kernel
    /// artifact); absence selects the container target (FROM is a base image).
    Build {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Container target: build backend. `docker` (default) shells out
        /// to `docker build`; `umf` uses the UMF-native engine. The
        /// engine path is gated for now — it currently supports
        /// single-stage container recipes only (multi-stage and the
        /// UMF-specific directives land in later issues). The flag will
        /// be removed once #79 cuts docker dispatch entirely.
        #[arg(long, value_enum, default_value_t = BuildEngine::Docker)]
        engine: BuildEngine,
        /// Container target: reference under which the built image is
        /// registered (e.g. `registry.example.com/repo:tag`). Required for
        /// container builds. The same value is used as the runtime image tag,
        /// so `docker run <tag>` works after the build. VM builds ignore it
        /// in this release (an OCI artifact for VM builds lands in a
        /// follow-up).
        #[arg(long)]
        tag: Option<String>,
        /// Container target: target platform in `os/arch` form (e.g.
        /// `linux/amd64`).
        #[arg(long)]
        platform: Option<String>,
        /// Container target: BuildKit secret in `id=<id>,src=<path>` or
        /// `id=<id>,env=<NAME>` form. Repeatable.
        #[arg(long, value_name = "SPEC")]
        secret: Vec<String>,
        /// Container target: push the built image to the registry implied
        /// by `--tag`.
        #[arg(long)]
        push: bool,
        /// Override the OCI image-layout directory. Defaults to
        /// `$XDG_CACHE_HOME/umf/oci-layout` or `~/.cache/umf/oci-layout`.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
        /// Container target: allow plain-HTTP push (e.g. for a local
        /// `registry:2` running on `localhost:<port>`). Off by default.
        #[arg(long)]
        insecure_registry: bool,
        /// Registry username. When omitted, UMF looks up credentials in
        /// `UMF_REGISTRY_USERNAME`/`UMF_REGISTRY_PASSWORD` env vars and then
        /// in `~/.docker/config.json`. Combine with `--password-stdin` to
        /// supply the password without leaking it through shell history.
        #[arg(long, value_name = "NAME")]
        username: Option<String>,
        /// Read the registry password from stdin. Intended to keep secrets
        /// out of process listings and shell history. Use with `--username`;
        /// ignored otherwise.
        #[arg(long)]
        password_stdin: bool,
        /// VM target: output path for the produced sparse raw disk image.
        /// Required for VM builds.
        #[arg(long, value_name = "PATH")]
        disk_out: Option<PathBuf>,
        /// VM target: explicit path to a `systemd-bootx64.efi` binary,
        /// short-circuiting the bootloader resolver.
        #[arg(long, value_name = "PATH")]
        bootloader_path: Option<PathBuf>,
        /// VM target: OCI reference to a bootloader artifact (`type=bootloader`)
        /// the resolver will try to pull when no override is given.
        #[arg(long, value_name = "REF")]
        bootloader_ref: Option<String>,
        /// VM target: total disk image size in bytes. Defaults to 512 MiB.
        #[arg(long, value_name = "BYTES")]
        disk_size: Option<u64>,
        /// VM target: EFI System Partition size in bytes. Defaults to 500 MiB
        /// (per spec).
        #[arg(long, value_name = "BYTES")]
        esp_size: Option<u64>,
        /// VM target: explicit path to a rootfs tarball (gzipped or plain),
        /// short-circuiting the ROOTFS resolver chain. Useful for air-gapped
        /// builds and tests.
        #[arg(long, value_name = "PATH")]
        rootfs_tarball: Option<PathBuf>,
        /// VM target: OCI reference to a rootfs artifact (`type=rootfs`)
        /// the resolver will try to pull when no override is given.
        #[arg(long, value_name = "REF")]
        rootfs_ref: Option<String>,
        /// Hidden test seam: explicit path to a kernel tarball for the
        /// FROM resolver. Not exposed in `--help`. Sovereign builds will
        /// use the registry-URL replacement mechanism instead.
        #[arg(long, value_name = "PATH", hide = true)]
        from_kernel_path: Option<PathBuf>,
        /// Hidden test seam: OCI ref to pull as the FROM kernel artifact.
        /// Not exposed in `--help`.
        #[arg(long, value_name = "REF", hide = true)]
        from_kernel_ref: Option<String>,
        /// VM target: persist the unpacked staging tree at this path after
        /// the build finishes (otherwise it's dropped with the tempdir).
        /// Debugging aid.
        #[arg(long, value_name = "PATH")]
        staging_keep: Option<PathBuf>,
    },
    /// Inspect a resolved OCI artifact's UMF labels and shape.
    Inspect {
        /// OCI reference (`registry/repo:tag` or `registry/repo@digest`).
        reference: String,
    },
    /// Report which host runtimes UMF needs and what's actually
    /// installed. Pass a `.umf` file to scope the report to a specific
    /// build; without one, the full set of known runtimes is listed.
    Doctor {
        /// Optional `.umf` source whose requirements should be checked.
        path: Option<PathBuf>,
    },
}

/// AST output format for `umf parse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ParseFormat {
    /// Human-readable table summary (default).
    Table,
    /// JSON representation (machine-friendly; for tooling and IDEs).
    Json,
    /// Rust `Debug` representation (verbose; mostly for debugging the parser).
    Debug,
}

/// Container build backend selector.
///
/// Default is the docker-dispatch path (`docker build` + import into the
/// OCI layout). `umf` selects the UMF-native engine — an internal flag
/// while #76/#77/#78 close the parity gap; once issue #79 lands the
/// engine becomes unconditional and this flag goes away.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Default)]
enum BuildEngine {
    /// Translate the AST to a Dockerfile and shell out to `docker build`.
    #[default]
    Docker,
    /// UMF-native build engine — bundle prep + libcontainer + overlay
    /// in-process, no docker dispatch. Requires kernel overlayfs +
    /// `CAP_SYS_ADMIN` in this revision (see issue #84 for the rootless
    /// follow-up).
    Umf,
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();

    match cli.command {
        Command::Parse { path, format } => run_parse(&path, format),
        Command::Build {
            path,
            engine,
            tag,
            platform,
            secret,
            push,
            layout_dir,
            insecure_registry,
            username,
            password_stdin,
            disk_out,
            bootloader_path,
            bootloader_ref,
            disk_size,
            esp_size,
            rootfs_tarball,
            rootfs_ref,
            from_kernel_path,
            from_kernel_ref,
            staging_keep,
        } => match run_build(BuildArgs {
            path: &path,
            engine,
            tag: tag.as_deref(),
            platform,
            secret_specs: &secret,
            push,
            layout_dir_override: layout_dir.as_deref(),
            insecure_registry,
            username: username.as_deref(),
            password_stdin,
            disk_out: disk_out.as_deref(),
            bootloader_path: bootloader_path.as_deref(),
            bootloader_ref: bootloader_ref.as_deref(),
            disk_size,
            esp_size,
            rootfs_tarball: rootfs_tarball.as_deref(),
            rootfs_ref: rootfs_ref.as_deref(),
            from_kernel_path: from_kernel_path.as_deref(),
            from_kernel_ref: from_kernel_ref.as_deref(),
            staging_keep: staging_keep.as_deref(),
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Inspect { .. } => run_stub("inspect"),
        Command::Doctor { path } => run_doctor(path.as_deref()),
    }
}

fn run_parse(path: &Path, format: ParseFormat) -> ExitCode {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(io_err) => {
            eprintln!("error: cannot read {}: {io_err}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let source_name = path.display().to_string();
    match umf_parser::parse(&source) {
        Ok(ast) => match format {
            ParseFormat::Table => {
                print!("{}", render::render_ast(&ast, path));
                ExitCode::SUCCESS
            }
            ParseFormat::Json => match serde_json::to_string_pretty(&ast) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(json_err) => {
                    eprintln!("error: cannot serialize AST as JSON: {json_err}");
                    ExitCode::FAILURE
                }
            },
            ParseFormat::Debug => {
                println!("{ast:#?}");
                ExitCode::SUCCESS
            }
        },
        Err(diagnostics) => {
            let mut stderr = std::io::stderr().lock();
            for diag in &diagnostics {
                let _ = umf_parser::diagnostics::report(diag, &mut stderr, &source_name, &source);
            }
            ExitCode::FAILURE
        }
    }
}

fn run_stub(name: &str) -> ExitCode {
    eprintln!("error: `{name}` subcommand not yet implemented");
    ExitCode::FAILURE
}

// ── `umf doctor` ────────────────────────────────────────────────────────────

fn run_doctor(path: Option<&Path>) -> ExitCode {
    let detected = detect_all();
    print_doctor_report(&detected);

    // When a source file is supplied, scope a per-build verdict.
    if let Some(path) = path {
        println!();
        match std::fs::read_to_string(path) {
            Err(err) => {
                eprintln!("error: cannot read {}: {err}", path.display());
                return ExitCode::FAILURE;
            }
            Ok(source) => match umf_parser::parse(&source) {
                Err(diagnostics) => {
                    let source_name = path.display().to_string();
                    let mut stderr = std::io::stderr().lock();
                    for diag in &diagnostics {
                        let _ = umf_parser::diagnostics::report(
                            diag,
                            &mut stderr,
                            &source_name,
                            &source,
                        );
                    }
                    return ExitCode::FAILURE;
                }
                Ok(ast) => {
                    let required = compute_requirements(&ast);
                    println!("This build needs:");
                    if required.container_runtime {
                        println!(
                            "  - container runtime ({})",
                            detected
                                .container_runtime
                                .as_ref()
                                .map(|r| format!("FOUND: {}", r.kind.name()))
                                .unwrap_or_else(|| "MISSING".into()),
                        );
                    }
                    if required.qemu {
                        println!(
                            "  - {} ({})",
                            Architecture::host().qemu_binary_name(),
                            if detected.qemu_path.is_some() {
                                "FOUND".to_string()
                            } else {
                                "MISSING".to_string()
                            },
                        );
                    }
                    if required.kvm {
                        println!(
                            "  - /dev/kvm ({})",
                            match detected.kvm_status {
                                KvmStatus::Accessible => "ACCESSIBLE".to_string(),
                                KvmStatus::PresentNoPermission =>
                                    "PRESENT BUT NO PERMISSION (add user to `kvm` group)".into(),
                                KvmStatus::Absent => "ABSENT (TCG fallback will be slow)".into(),
                            },
                        );
                    }
                    if !required.container_runtime && !required.qemu && !required.kvm {
                        println!("  - nothing! (pure-Rust pipeline covers this build)");
                    }
                    match verify_requirements(&required) {
                        Ok(_) => println!("Status: ready to build."),
                        Err(err) => {
                            println!("Status: blocked");
                            eprintln!("{err}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
            },
        }
    }

    ExitCode::SUCCESS
}

fn print_doctor_report(detected: &DetectedRuntimes) {
    println!("Detected runtimes on this host:");
    match &detected.container_runtime {
        Some(r) => println!(
            "  container runtime: {} at {}",
            r.kind.name(),
            r.path.display()
        ),
        None => println!("  container runtime: <none on PATH>"),
    }
    let qemu_name = Architecture::host().qemu_binary_name();
    match &detected.qemu_path {
        Some(p) => println!("  {qemu_name}: {}", p.display()),
        None => println!("  {qemu_name}: <none on PATH>"),
    }
    println!(
        "  /dev/kvm: {}",
        match detected.kvm_status {
            KvmStatus::Accessible => "accessible".to_string(),
            KvmStatus::PresentNoPermission =>
                "present, no permission (add user to `kvm` group)".into(),
            KvmStatus::Absent => "absent (no hardware acceleration)".into(),
        },
    );
}

// ── `umf build` ─────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
enum CliBuildError {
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
    #[error("runtime: {0}")]
    Runner(#[from] RunnerError),
    #[error("build (container): {0}")]
    Build(#[from] BuildError),
    #[error("build (engine): {0}")]
    EngineBuild(#[from] EngineBuildError),
    #[error("build (vm): {0}")]
    Disk(#[from] DiskBuildError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// Bundled `umf build` flags. Threaded through `run_build` to avoid a
/// many-argument function signature.
struct BuildArgs<'a> {
    path: &'a Path,
    engine: BuildEngine,
    tag: Option<&'a str>,
    platform: Option<String>,
    secret_specs: &'a [String],
    push: bool,
    layout_dir_override: Option<&'a Path>,
    insecure_registry: bool,
    username: Option<&'a str>,
    password_stdin: bool,
    disk_out: Option<&'a Path>,
    bootloader_path: Option<&'a Path>,
    bootloader_ref: Option<&'a str>,
    disk_size: Option<u64>,
    esp_size: Option<u64>,
    rootfs_tarball: Option<&'a Path>,
    rootfs_ref: Option<&'a str>,
    from_kernel_path: Option<&'a Path>,
    from_kernel_ref: Option<&'a str>,
    staging_keep: Option<&'a Path>,
}

fn run_build(args: BuildArgs<'_>) -> Result<(), CliBuildError> {
    let source = std::fs::read_to_string(args.path).map_err(|err| CliBuildError::ReadFile {
        path: args.path.display().to_string(),
        err,
    })?;
    let source_name = args.path.display().to_string();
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
    // qemu / docker / podman is missing. Detection uses the target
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
        None => default_layout_dir()?,
    };
    let layout = ImageLayout::init(&layout_dir)?;
    info!(layout = %layout_dir.display(), "layout ready");

    let rt = tokio::runtime::Runtime::new()?;

    if is_vm_build(&ast) {
        run_vm_build(&args, &ast, &layout, &layout_dir, &rt)
    } else {
        run_container_build(&args, &ast, &layout, &layout_dir, &rt)
    }
}

fn is_vm_build(ast: &Ast) -> bool {
    // VM intent is signalled by the presence of FIRMWARE.
    ast.stages.first().is_some_and(|s| {
        s.directives
            .iter()
            .any(|d| matches!(d, Directive::Firmware(_)))
    })
}

fn run_container_build(
    args: &BuildArgs<'_>,
    ast: &Ast,
    layout: &ImageLayout,
    layout_dir: &Path,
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

    let context_dir = args
        .path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    // Engine selection: --engine=umf routes through the UMF-native
    // build engine (no docker). --engine=docker (default) shells out
    // to `docker build` as before.
    let entry = match args.engine {
        BuildEngine::Umf => {
            info!(engine = "umf", "engine-native container build");
            let engine_options = EngineBuildOptions::default();
            rt.block_on(build_single_stage(
                layout,
                &context_dir,
                ast,
                tag,
                &engine_options,
            ))?
        }
        BuildEngine::Docker => {
            let runner = ContainerRunner::detect()?;
            info!(runtime = runner.name(), binary = %runner.binary().display(), "runtime detected");

            let options = BuilderOptions {
                secrets,
                platform: args.platform.clone(),
                keep_runtime_tag: true,
            };

            rt.block_on(build_multi_stage(
                &runner,
                layout,
                &context_dir,
                ast,
                tag,
                &options,
            ))?
        }
    };
    info!(
        manifest = %entry.digest,
        size = entry.size,
        "image registered in layout",
    );
    println!("Built {tag} -> {digest}", digest = entry.digest);

    if args.push {
        let client = registry_client_for(&reference, args.insecure_registry);
        info!(reference = %tag, "pushing to registry");
        let override_ = build_credential_override(args.username, args.password_stdin)?;
        let auth = resolve_auth_for(Some(reference.registry()), &override_);
        rt.block_on(client.push(&reference, tag, layout, &auth))?;
        println!("Pushed {tag}");
    } else {
        println!(
            "Layout: {layout}\n(use --push to upload to the registry implied by --tag)",
            layout = layout_dir.display(),
        );
    }

    Ok(())
}

fn run_vm_build(
    args: &BuildArgs<'_>,
    ast: &Ast,
    layout: &ImageLayout,
    _layout_dir: &Path,
    rt: &tokio::runtime::Runtime,
) -> Result<(), CliBuildError> {
    let disk_out = args.disk_out.ok_or(CliBuildError::MissingDiskOut)?;

    // Container-only flags don't apply to the VM target.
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
        "Built VM disk: {disk}\n  \
         size: {size} bytes\n  \
         ESP: {esp_start}..+{esp_size}\n  \
         firmware: {fw:?}\n  \
         bootloader: {bl:?} ({bsrc})\n  \
         rootfs: {rsrc}\n  \
         kernel: {ksrc}\n  \
         staging: {staging}",
        disk = out.disk_path.display(),
        size = out.disk_size_bytes,
        esp_start = out.esp_start_bytes,
        esp_size = out.esp_size_bytes,
        fw = out.firmware,
        bl = out.bootloader,
        bsrc = bootloader_descr,
        rsrc = rootfs_descr,
        ksrc = kernel_descr,
        staging = staging_descr,
    );
    Ok(())
}

fn parse_secret_spec(spec: &str) -> Result<SecretInput, String> {
    // Format: id=<id>,src=<path>  OR  id=<id>,env=<NAME>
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

fn default_layout_dir() -> Result<PathBuf, CliBuildError> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("umf").join("oci-layout"));
    }
    let home = std::env::var("HOME")
        .map_err(|_| CliBuildError::LayoutDir("$HOME not set; pass --layout-dir".into()))?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("umf")
        .join("oci-layout"))
}

/// Translate the `--username` / `--password-stdin` flag pair into a
/// [`CredentialOverride`]. When `--username` is absent the result is the
/// `Default` override (the resolver then falls through to env vars and
/// `~/.docker/config.json`).
fn build_credential_override(
    username: Option<&str>,
    password_stdin: bool,
) -> Result<CredentialOverride, CliBuildError> {
    if password_stdin && username.is_none() {
        return Err(CliBuildError::PasswordStdinWithoutUsername);
    }
    let Some(user) = username else {
        return Ok(CredentialOverride::default());
    };
    let password = if password_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_line(&mut buf)
            .map_err(CliBuildError::PasswordStdin)?;
        // Strip trailing newline written by interactive shells / `echo`.
        Some(buf.trim_end_matches(['\r', '\n']).to_string())
    } else {
        None
    };
    Ok(CredentialOverride {
        username: Some(user.to_string()),
        password,
    })
}

fn registry_client_for(reference: &Reference, insecure: bool) -> RegistryClient {
    let registry = reference.registry().to_string();
    let cfg = if insecure {
        ClientConfig {
            protocol: ClientProtocol::HttpsExcept(vec![registry]),
            ..Default::default()
        }
    } else {
        ClientConfig::default()
    };
    RegistryClient::with_config(cfg)
}
