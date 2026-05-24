//! `umf` CLI — entrypoint for the Universal Machine Format reference implementation.
//!
//! Subcommands wire `umf-parser` (source → AST) and `umf-builder` (AST → OCI
//! artifacts):
//!
//! * `umf parse` — exercises the full lexer + grammar + validation pipeline
//!   and renders diagnostics via ariadne. Default output is a human-readable
//!   table summary (see [`render`]); `--format=json` emits the AST as JSON
//!   for tooling; `--format=debug` emits the Rust `Debug` representation.
//! * `umf build` — end-to-end build. For the container target, parses the
//!   source and hands the AST to
//!   [`umf_builder::engine_build::build`](umf_builder::engine_build::build),
//!   the in-process UMF-native engine — no external container-build CLI is
//!   required. The resulting image lands in the on-disk OCI layout under
//!   the supplied `--tag`, ready to `podman load` / hand to `containerd` /
//!   push directly to a registry.
//!   `--push` ships the layout's image to the registry implied by the tag.
//! * `umf inspect` — placeholder until #8's introspect helper gets a CLI
//!   surface (next iteration).
//! * `umf doctor` — what's installed on the host, plus a per-source
//!   verdict on whether the build will run.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use oci_client::Reference;
use oci_client::client::{ClientConfig, ClientProtocol};
use thiserror::Error;
use tracing::info;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::format::FmtSpan;
use umf_builder::disk::{DiskBuildError, DiskBuildOptions, build_vm};
use umf_builder::engine_build::{
    EngineBuildError, EngineBuildOptions, SecretInput, SecretSource, build as engine_build,
};
use umf_builder::host_requirements::{
    DetectedRuntimes, KvmStatus, MissingRuntimeError, compute_requirements, detect_all,
    detect_all_for, verify_requirements, verify_requirements_for,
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
    /// Trace output format. `text` (default) keeps today's log shape;
    /// `json` emits one structured JSON object per span event for
    /// piping into `jq` / Loki / Honeycomb; `pretty` emits the
    /// tracing-subscriber tree-shaped human format.
    #[arg(long, global = true, value_enum, value_name = "FORMAT")]
    trace_format: Option<TraceFormat>,
    /// Where trace output goes. `stderr` (default) and `stdout` are
    /// special tokens; anything else is treated as a file path the
    /// run will overwrite + append to.
    #[arg(long, global = true, value_name = "DEST")]
    trace_output: Option<String>,
    /// Tracing level filter — sugar over `RUST_LOG`. Accepts
    /// `trace|debug|info|warn|error`. `RUST_LOG`, when set, wins —
    /// this flag is the fallback when the env var is absent.
    #[arg(long, global = true, value_name = "LEVEL")]
    trace_level: Option<String>,

    #[command(subcommand)]
    command: Command,
}

/// Output format for tracing spans + events. Defaults to `text` so
/// existing tooling that grep-parses the log lines keeps working
/// unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum TraceFormat {
    /// Compact human-readable lines (the pre-#112 default).
    Text,
    /// One structured JSON object per event / span — pipeable to
    /// `jq`, Loki, Honeycomb, Datadog.
    Json,
    /// `tracing-subscriber` pretty layer — tree-shaped, multi-line,
    /// best for local debugging.
    Pretty,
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
        /// Container target: reference under which the built image is
        /// registered (e.g. `registry.example.com/repo:tag`). Required for
        /// container builds; VM builds ignore it in this release (an
        /// OCI artifact for VM builds lands in a follow-up).
        #[arg(long)]
        tag: Option<String>,
        /// Container target: target platform in `os/arch` form (e.g.
        /// `linux/amd64`). Cross-arch container builds are tracked as a
        /// follow-up; today this flag is honoured only for VM-target
        /// preflight (qemu-system-<arch> detection).
        #[arg(long)]
        platform: Option<String>,
        /// Build-time secret in `id=<id>,src=<path>` or
        /// `id=<id>,env=<NAME>` form, matching BuildKit. Repeatable.
        /// Secrets are bind-mounted at `/run/secrets/<id>` (or the
        /// directive's explicit `target=`) for the duration of any
        /// RUN step that references them via `RUN --mount=type=secret,
        /// id=<id>`. Never enters a layer.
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
        /// Per-build metrics report rendering. `text` (default) prints
        /// a column-aligned "Build summary" at end of the build;
        /// `json` writes structured JSON suitable for CI consumption;
        /// `none` suppresses the summary entirely.
        #[arg(long, value_enum, value_name = "FORMAT", default_value_t = MetricsFormat::Text)]
        metrics: MetricsFormat,
        /// Write the metrics report to a file (in addition to
        /// printing). Use with any `--metrics` mode except `none`.
        #[arg(long, value_name = "PATH")]
        metrics_output: Option<PathBuf>,
    },
    /// Execute a previously-built image. The target type is detected from
    /// the image's `org.imagilux.umf.type` label: container artifacts run
    /// via the linked-in libcontainer runtime (no host container CLI
    /// needed); VM / bootc / unikernel artifacts require a backend that
    /// isn't shipped yet and are rejected with a diagnostic pointing at
    /// the relevant follow-up issue.
    Run {
        /// OCI reference (`registry/repo:tag` or `registry/repo@digest`).
        /// Looked up in the on-disk layout first; pulled from the
        /// registry implied by the ref if absent.
        reference: String,
        /// Allocate a pseudo-TTY for the container — same shape as
        /// `podman run -i`. Required when running an interactive shell
        /// or any program that checks `isatty(0)`.
        #[arg(short, long)]
        interactive: bool,
        /// Set an environment variable inside the container in
        /// `KEY=VALUE` form. Merged with the image's `Env`; on key
        /// collision, the CLI value wins. Repeatable.
        #[arg(short = 'e', long = "env", value_name = "KEY=VAL")]
        env_overrides: Vec<String>,
        /// Override the image's `ENTRYPOINT`. Passed verbatim as the
        /// first argv element; the image's `CMD` is dropped (mirrors
        /// the standard `--entrypoint` convention).
        #[arg(long, value_name = "CMD")]
        entrypoint: Option<String>,
        /// Preserve the on-disk OCI bundle prepared for this run after
        /// the container exits. Path is printed to stderr on completion.
        /// Use for debugging the bundle contents libcontainer saw.
        #[arg(long)]
        keep_bundle: bool,
        /// Override the OCI image-layout directory. Defaults to
        /// `$XDG_CACHE_HOME/umf/oci-layout` or `~/.cache/umf/oci-layout`.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
        /// Container target: allow plain-HTTP pull (e.g. for a local
        /// `registry:2` on `localhost:<port>`). Off by default.
        #[arg(long)]
        insecure_registry: bool,
        /// Registry username. When omitted, UMF looks up credentials
        /// in `UMF_REGISTRY_USERNAME`/`UMF_REGISTRY_PASSWORD` env vars
        /// and then in `~/.docker/config.json`. Combine with
        /// `--password-stdin`.
        #[arg(long, value_name = "NAME")]
        username: Option<String>,
        /// Read the registry password from stdin. Use with
        /// `--username`; ignored otherwise.
        #[arg(long)]
        password_stdin: bool,
        /// Override the image's `CMD` and arguments. Everything after
        /// the reference (or after a literal `--`) is collected as
        /// argv after the entrypoint. Use `--` if the args start with
        /// a dash. Container target only.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        cmd: Vec<String>,
        /// VM target only: select the VMM backend. Supported values:
        /// `qemu` (universal, mature), `ch` (Cloud Hypervisor — Rust-
        /// native, faster boot, requires `--firmware PATH`). Implies
        /// VM-target dispatch — combine with `--disk` to boot a sparse
        /// disk image until VM artifacts in the OCI layout land in a
        /// follow-up.
        #[arg(long, value_name = "BACKEND")]
        vmm: Option<String>,
        /// VM target only: path to the sparse raw disk image to boot.
        /// Transitional until VM builds emit into the OCI layout
        /// (today they emit to `umf build --disk-out PATH`); pair this
        /// flag with `--vmm=qemu` to launch a previously-built VM.
        #[arg(long, value_name = "PATH")]
        disk: Option<PathBuf>,
        /// VM target only: optional OVMF / EDK II firmware override.
        /// When absent the backend uses its default UEFI firmware
        /// resolution (`-bios` lookup for QEMU).
        #[arg(long, value_name = "PATH")]
        firmware: Option<PathBuf>,
        /// VM target only: guest RAM in MiB. Default 1024.
        #[arg(long, value_name = "MIB")]
        memory: Option<u32>,
        /// VM target only: guest vCPU count. Default 2.
        #[arg(long, value_name = "N")]
        cpus: Option<u32>,
        /// VM target only: host:guest port forward (e.g. `8080:80` or
        /// `8080:80/udp`). Implemented via user-mode networking;
        /// repeatable.
        #[arg(short = 'p', long = "port-forward", value_name = "HOST:GUEST")]
        port_forwards: Vec<String>,
        /// VM target only: render qemu's display in a graphical window
        /// instead of `-display none -serial mon:stdio`. Off by default;
        /// the headless mode is what powers automation / CI use.
        #[arg(long)]
        graphic: bool,
    },
    /// Manage images in the on-disk OCI layout. With no action flag
    /// (the default), lists the cached refs in a table with REF /
    /// TYPE / SIZE / DIGEST columns. `--remove <REF>...` drops one
    /// or more refs; `--prune` GCs blobs that aren't reachable from
    /// any surviving manifest (combine with `--remove` to delete +
    /// GC in one shot). `--format=json` emits structured output
    /// suitable for tooling.
    ///
    /// (The action lives here rather than under a separate `rmi`
    /// subcommand because removing images is an image-management
    /// operation — every `images` action acts on the same layout.)
    Images {
        /// Override the OCI image-layout directory.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
        /// Output format. `table` (default) is human-readable;
        /// `json` dumps the full per-ref entry shape. Honoured by
        /// list and (in a smaller way) by remove + prune reports.
        #[arg(long, value_enum, default_value_t = ImagesFormat::Table)]
        format: ImagesFormat,
        /// Explicit "list the cached refs" action. Equivalent to
        /// passing no action flag at all — exposed so scripted
        /// invocations can be unambiguous about their intent.
        #[arg(long, conflicts_with = "remove")]
        list: bool,
        /// One or more refs to remove from the layout. Repeatable
        /// or space-separated (e.g. `--remove ref1 ref2 ref3`).
        /// Blobs aren't touched unless `--prune` is also passed.
        #[arg(long, value_name = "REF", num_args = 1..)]
        remove: Vec<String>,
        /// Walk the index and delete blobs no longer reachable from
        /// any surviving manifest. Pair with `--remove` to remove +
        /// GC in one shot; on its own, just GCs the layout.
        #[arg(long)]
        prune: bool,
    },
    /// Push an existing image from the layout to the registry implied
    /// by its ref. Same credential / TLS resolution as `umf build --push`.
    Push {
        /// OCI reference already present in the layout.
        reference: String,
        /// Allow plain-HTTP push (e.g. for a local `registry:2`).
        #[arg(long)]
        insecure_registry: bool,
        /// Registry username. When omitted, falls back to env vars +
        /// `~/.docker/config.json`.
        #[arg(long, value_name = "NAME")]
        username: Option<String>,
        /// Read registry password from stdin (use with `--username`).
        #[arg(long)]
        password_stdin: bool,
        /// Override the OCI image-layout directory.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
    },
    /// Pull an image from the registry implied by its ref into the
    /// layout without building anything. Useful to pre-warm a `FROM`
    /// base for offline builds.
    Pull {
        /// OCI reference to pull.
        reference: String,
        /// Allow plain-HTTP pull (e.g. for a local `registry:2`).
        #[arg(long)]
        insecure_registry: bool,
        /// Registry username.
        #[arg(long, value_name = "NAME")]
        username: Option<String>,
        /// Read registry password from stdin (use with `--username`).
        #[arg(long)]
        password_stdin: bool,
        /// Override the OCI image-layout directory.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
    },
    /// Save one or more refs from the layout to an OCI Image Layout
    /// tarball. Round-trip compatible with `skopeo copy
    /// oci-archive:<file>` and the `docker save` archive format.
    Save {
        /// One or more refs to save.
        #[arg(required = true)]
        references: Vec<String>,
        /// Output tarball path. Use `-` for stdout.
        #[arg(short, long, value_name = "PATH")]
        output: PathBuf,
        /// Override the OCI image-layout directory.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
    },
    /// Load an OCI Image Layout tarball into the local layout. Use
    /// with `umf save`'s output or any `oci-archive:` produced by
    /// skopeo / docker save.
    Load {
        /// Input tarball path. Use `-` for stdin.
        #[arg(short, long, value_name = "PATH")]
        input: PathBuf,
        /// When a ref in the archive already exists in the layout,
        /// replace it. Without `--overwrite` the load errors fast
        /// and the layout is left untouched.
        #[arg(long)]
        overwrite: bool,
        /// Override the OCI image-layout directory.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
    },
    /// Interactive debugger. Today supports container builds via
    /// `umf debug build <recipe>`. The build pauses before each
    /// RUN/ADD/metadata directive and offers a small REPL with
    /// continue / step / inspect / breakpoint / quit. Use it to walk
    /// through a recipe and see what each directive does without
    /// rebuilding from scratch every time.
    Debug {
        #[command(subcommand)]
        what: DebugTarget,
    },
    /// Benchmark a recipe — run the build N times under controlled
    /// conditions (1 cold-cache + N warm-cache by default) and report
    /// median / p99 / min / max wall-clock timing along with cache-
    /// determinism flags (layer count + total bytes should be
    /// invariant across warm runs of a deterministic recipe).
    Bench {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Number of warm-cache measurement runs. Default 5.
        #[arg(long, default_value_t = 5)]
        runs: usize,
        /// Pre-measurement warmup runs (excluded from aggregate stats).
        #[arg(long, default_value_t = 0)]
        warmup: usize,
        /// Skip the warm runs entirely — only measure one cold-cache
        /// build.
        #[arg(long)]
        cold_only: bool,
        /// Output format. `text` (default) prints a human-readable
        /// table; `json` dumps the structured `BenchReport` for CI
        /// regression tracking.
        #[arg(long, value_enum, default_value_t = BenchFormat::Text)]
        format: BenchFormat,
        /// Where to put the per-bench layout dir. Default: a tempdir
        /// so production caches stay clean.
        #[arg(long, value_name = "PATH")]
        layout_dir: Option<PathBuf>,
        /// Container target: tag the benched image lands under. Used
        /// only to give the underlying `umf build` invocations a
        /// concrete `--tag`; the registry is never contacted.
        #[arg(long, value_name = "REF", default_value = "umf-bench/local:latest")]
        tag: String,
    },
    /// Inspect a resolved OCI artifact's UMF labels, runtime config,
    /// layer composition, and history. Pulls the image from the
    /// registry implied by the reference if it isn't already in the
    /// local layout.
    Inspect {
        /// OCI reference (`registry/repo:tag` or `registry/repo@digest`).
        reference: String,
        /// Output format. `table` (default) is the human-readable
        /// summary; `json` dumps the full structured data the
        /// table is built from (target type, runtime config, layers,
        /// history, labels, manifest + config digests).
        #[arg(long, value_enum, default_value_t = InspectFormat::Table)]
        format: InspectFormat,
        /// In the table view, also enumerate blob digests + sizes per
        /// layer. No-op for `--format=json` (which always includes
        /// blob info).
        #[arg(long)]
        show_blobs: bool,
        /// Override the OCI image-layout directory. Defaults to
        /// `$XDG_CACHE_HOME/umf/oci-layout` or `~/.cache/umf/oci-layout`.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
        /// Allow plain-HTTP pull (e.g. for a local `registry:2` on
        /// `localhost:<port>`).
        #[arg(long)]
        insecure_registry: bool,
        /// Registry username for the pull-on-miss path. Same
        /// resolution chain as `umf build --push` / `umf run`.
        #[arg(long, value_name = "NAME")]
        username: Option<String>,
        /// Read the registry password from stdin. Use with `--username`.
        #[arg(long)]
        password_stdin: bool,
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

/// Output format for `umf inspect`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum InspectFormat {
    /// Human-readable table summary (default).
    Table,
    /// Structured JSON for tooling — the full L0 profile, runtime
    /// config, layers, history, labels.
    Json,
}

/// Output format for the `umf build` metrics report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum MetricsFormat {
    /// Column-aligned "Build summary" table (default). Printed to
    /// stderr at the end of the build.
    Text,
    /// Structured JSON. Pipe-friendly for CI.
    Json,
    /// Suppress the summary entirely.
    None,
}

/// Output format for `umf bench`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BenchFormat {
    /// Human-readable bench report (default).
    Text,
    /// Structured JSON `BenchReport` for CI / regression-tracking.
    Json,
}

/// Output format for `umf images`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ImagesFormat {
    /// Column-aligned table (default).
    Table,
    /// Structured JSON for tooling.
    Json,
}

/// What `umf debug` is debugging. Today only `build` is supported;
/// future targets (run-time, image inspection, etc.) plug in here
/// without breaking the top-level `umf debug` shape.
#[derive(Debug, Subcommand)]
enum DebugTarget {
    /// Step through a container build directive-by-directive.
    Build {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Container target: tag the debugged image will land under.
        #[arg(long, default_value = "umf-debug/local:latest")]
        tag: String,
        /// Override the OCI image-layout directory. Defaults to a
        /// per-debug tempdir so production caches stay clean.
        #[arg(long, value_name = "PATH")]
        layout_dir: Option<PathBuf>,
        /// Preset breakpoints, comma-separated 1-based step indices
        /// (e.g. `--break-on=3,5`). When set, `c` (continue) runs
        /// until the next breakpoint instead of to the end.
        #[arg(long, value_name = "INDEX[,INDEX...]")]
        break_on: Option<String>,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Err(err) = setup_tracing(
        cli.trace_format.unwrap_or(TraceFormat::Text),
        cli.trace_output.as_deref(),
        cli.trace_level.as_deref(),
    ) {
        eprintln!("error: tracing setup failed: {err}");
        return ExitCode::FAILURE;
    }

    match cli.command {
        Command::Parse { path, format } => run_parse(&path, format),
        Command::Build {
            path,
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
            metrics,
            metrics_output,
        } => match run_build(BuildArgs {
            path: &path,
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
            metrics,
            metrics_output: metrics_output.as_deref(),
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Run {
            reference,
            interactive,
            env_overrides,
            entrypoint,
            keep_bundle,
            layout_dir,
            insecure_registry,
            username,
            password_stdin,
            cmd,
            vmm,
            disk,
            firmware,
            memory,
            cpus,
            port_forwards,
            graphic,
        } => match run_run(RunArgs {
            reference: &reference,
            interactive,
            env_overrides: &env_overrides,
            entrypoint: entrypoint.as_deref(),
            keep_bundle,
            layout_dir_override: layout_dir.as_deref(),
            insecure_registry,
            username: username.as_deref(),
            password_stdin,
            cmd: &cmd,
            vmm: vmm.as_deref(),
            disk: disk.as_deref(),
            firmware: firmware.as_deref(),
            memory,
            cpus,
            port_forwards: &port_forwards,
            graphic,
        }) {
            Ok(exit_code) => ExitCode::from(u8::try_from(exit_code.clamp(0, 255)).unwrap_or(0)),
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Images {
            layout_dir,
            format,
            list,
            remove,
            prune,
        } => match run_images(ImagesArgs {
            layout_dir_override: layout_dir.as_deref(),
            format,
            explicit_list: list,
            remove: &remove,
            prune,
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Push {
            reference,
            insecure_registry,
            username,
            password_stdin,
            layout_dir,
        } => match run_push_subcommand(
            &reference,
            insecure_registry,
            username.as_deref(),
            password_stdin,
            layout_dir.as_deref(),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Pull {
            reference,
            insecure_registry,
            username,
            password_stdin,
            layout_dir,
        } => match run_pull_subcommand(
            &reference,
            insecure_registry,
            username.as_deref(),
            password_stdin,
            layout_dir.as_deref(),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Save {
            references,
            output,
            layout_dir,
        } => match run_save(&references, &output, layout_dir.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Load {
            input,
            overwrite,
            layout_dir,
        } => match run_load(&input, overwrite, layout_dir.as_deref()) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Debug { what } => match what {
            DebugTarget::Build {
                path,
                tag,
                layout_dir,
                break_on,
            } => match run_debug_build(DebugBuildArgs {
                path: &path,
                tag: &tag,
                layout_dir_override: layout_dir.as_deref(),
                break_on: break_on.as_deref(),
            }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    eprintln!("error: {err}");
                    ExitCode::FAILURE
                }
            },
        },
        Command::Bench {
            path,
            runs,
            warmup,
            cold_only,
            format,
            layout_dir,
            tag,
        } => match run_bench(BenchArgs {
            path: &path,
            runs,
            warmup,
            cold_only,
            format,
            layout_dir_override: layout_dir.as_deref(),
            tag: &tag,
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Inspect {
            reference,
            format,
            show_blobs,
            layout_dir,
            insecure_registry,
            username,
            password_stdin,
        } => match run_inspect(InspectArgs {
            reference: &reference,
            format,
            show_blobs,
            layout_dir_override: layout_dir.as_deref(),
            insecure_registry,
            username: username.as_deref(),
            password_stdin,
        }) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Doctor { path } => run_doctor(path.as_deref()),
    }
}

/// Install the global tracing subscriber.
///
/// Honors three CLI surfaces (in order of precedence for each concern):
///
/// - **Filter**: `RUST_LOG` (env, wins if present) → `--trace-level` →
///   `info` default.
/// - **Format**: `--trace-format` (`text`/`json`/`pretty`), defaults
///   to `text` to preserve today's user-visible output shape.
/// - **Output**: `--trace-output` (`stderr`/`stdout`/`<path>`),
///   defaults to `stderr`.
///
/// Idempotent across re-init attempts in the same process (the
/// subscriber is set once; subsequent attempts are no-ops).
fn setup_tracing(
    format: TraceFormat,
    output: Option<&str>,
    level: Option<&str>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> {
    let env_filter = match EnvFilter::try_from_default_env() {
        Ok(f) => f,
        Err(_) => {
            let directive = level.unwrap_or("info");
            EnvFilter::try_new(directive)?
        }
    };

    let writer = open_trace_writer(output)?;

    // Each format variant builds a complete subscriber and installs
    // it. We can't reuse a single fmt::Subscriber across variants
    // because `.json()` / `.pretty()` change the type — installing
    // separately is the idiomatic dance.
    //
    // For json/pretty we ask for NEW + CLOSE span events so a
    // structured consumer sees `enter span umf.engine.run_step ... close`
    // pairs and can compute per-span timings without needing to
    // tail every event. Text format keeps today's behaviour (events
    // only) to avoid log churn for users on the default format.
    match format {
        TraceFormat::Text => {
            tracing_subscriber::fmt()
                .with_env_filter(env_filter)
                .with_writer(writer)
                .init();
        }
        TraceFormat::Json => {
            tracing_subscriber::fmt()
                .json()
                .with_current_span(true)
                .with_span_list(true)
                .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
                .with_env_filter(env_filter)
                .with_writer(writer)
                .init();
        }
        TraceFormat::Pretty => {
            tracing_subscriber::fmt()
                .pretty()
                .with_span_events(FmtSpan::NEW | FmtSpan::CLOSE)
                .with_env_filter(env_filter)
                .with_writer(writer)
                .init();
        }
    }
    Ok(())
}

/// Type alias for the trace-writer factory the subscriber keeps. Lives
/// outside [`open_trace_writer`] so the signature stays readable
/// (clippy's `type_complexity` lint refuses the inline form).
type WriterFactory = Box<dyn Fn() -> Box<dyn std::io::Write + Send + 'static> + Send + Sync>;
type BoxedError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// Resolve `--trace-output` to a writer factory the subscriber can
/// keep around. `stderr` / `stdout` are special; anything else is
/// treated as a file path opened in append mode (created if missing).
fn open_trace_writer(output: Option<&str>) -> Result<WriterFactory, BoxedError> {
    match output {
        None | Some("stderr") => Ok(Box::new(|| -> Box<dyn std::io::Write + Send + 'static> {
            Box::new(std::io::stderr())
        })),
        Some("stdout") => Ok(Box::new(|| -> Box<dyn std::io::Write + Send + 'static> {
            Box::new(std::io::stdout())
        })),
        Some(path) => {
            // Confirm we can open the path up front so the error
            // surfaces from `setup_tracing` rather than from the
            // first log line (which would happen after the
            // subscriber claimed success).
            let probe = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .map_err(|e| format!("--trace-output {path:?}: {e}"))?;
            drop(probe);
            let path = path.to_string();
            Ok(Box::new(
                move || -> Box<dyn std::io::Write + Send + 'static> {
                    // tracing-subscriber calls the factory once per
                    // write batch. If the file becomes unwriteable
                    // mid-run (disk full / unmounted) we fall back to
                    // stderr so the run keeps going — losing
                    // structured traces is preferable to panicking.
                    match std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&path)
                    {
                        Ok(f) => Box::new(f),
                        Err(_) => Box::new(std::io::stderr()),
                    }
                },
            ))
        }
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

// ── `umf images / rmi / push / pull` (layout management) ────────────────────

#[derive(Debug, Error)]
enum CliLayoutError {
    #[error("layout dir: {0}")]
    LayoutDir(String),
    #[error("registry: {0}")]
    Registry(#[from] umf_oci::registry::RegistryError),
    #[error("invalid OCI reference {reference:?}: {err}")]
    BadReference {
        reference: String,
        err: oci_client::ParseError,
    },
    #[error("ref not found in layout: {0}")]
    RefNotFound(String),
    #[error("read password from stdin: {0}")]
    PasswordStdin(std::io::Error),
    #[error("--password-stdin requires --username")]
    PasswordStdinWithoutUsername,
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON: {0}")]
    Json(#[from] serde_json::Error),
}

fn default_layout_dir_for_layout() -> Result<PathBuf, CliLayoutError> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("umf").join("oci-layout"));
    }
    let home = std::env::var("HOME")
        .map_err(|_| CliLayoutError::LayoutDir("$HOME not set; pass --layout-dir".into()))?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("umf")
        .join("oci-layout"))
}

fn resolve_layout_dir(override_: Option<&Path>) -> Result<PathBuf, CliLayoutError> {
    match override_ {
        Some(p) => Ok(p.to_path_buf()),
        None => default_layout_dir_for_layout(),
    }
}

fn layout_credential_override(
    username: Option<&str>,
    password_stdin: bool,
) -> Result<CredentialOverride, CliLayoutError> {
    if password_stdin && username.is_none() {
        return Err(CliLayoutError::PasswordStdinWithoutUsername);
    }
    let Some(user) = username else {
        return Ok(CredentialOverride::default());
    };
    let password = if password_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_line(&mut buf)
            .map_err(CliLayoutError::PasswordStdin)?;
        Some(buf.trim_end_matches(['\r', '\n']).to_string())
    } else {
        None
    };
    Ok(CredentialOverride {
        username: Some(user.to_string()),
        password,
    })
}

/// Compact per-ref summary for `umf images` (list action).
#[derive(Debug, serde::Serialize)]
struct ImagesRow {
    reference: String,
    digest: String,
    size_bytes: i64,
    umf_type: Option<String>,
}

/// Bundled args for `umf images`. The action (list / remove / prune)
/// is derived from which flags are populated:
///
/// - `remove` non-empty ⇒ remove (also runs prune if `prune` is set)
/// - `prune` true with empty `remove` ⇒ prune-only
/// - neither set, or `explicit_list` ⇒ list
struct ImagesArgs<'a> {
    layout_dir_override: Option<&'a Path>,
    format: ImagesFormat,
    explicit_list: bool,
    remove: &'a [String],
    prune: bool,
}

fn run_images(args: ImagesArgs<'_>) -> Result<(), CliLayoutError> {
    let layout_dir = resolve_layout_dir(args.layout_dir_override)?;
    let layout = ImageLayout::init(&layout_dir)?;

    let removing = !args.remove.is_empty();
    let pruning_only = args.prune && !removing;
    let listing = args.explicit_list || (!removing && !args.prune);

    if removing {
        images_remove(&layout, args.remove, args.prune)?;
    } else if pruning_only {
        images_prune_only(&layout)?;
    }
    if listing {
        images_list(&layout, args.format)?;
    }
    Ok(())
}

fn images_list(layout: &ImageLayout, format: ImagesFormat) -> Result<(), CliLayoutError> {
    let entries = layout.list_refs()?;

    // Build the rows — best-effort UMF-type lookup per ref via the
    // existing introspect helper. Failures (corrupt blob, missing
    // config) just leave the type column empty.
    let rows: Vec<ImagesRow> = entries
        .into_iter()
        .map(|(name, entry)| {
            let umf_type = umf_builder::introspect::introspect(layout, &name)
                .ok()
                .map(|p| format!("{:?}", p.kind).to_lowercase());
            ImagesRow {
                reference: name,
                digest: entry.digest,
                size_bytes: entry.size,
                umf_type,
            }
        })
        .collect();

    match format {
        ImagesFormat::Table => {
            if rows.is_empty() {
                println!("(no images in layout)");
                return Ok(());
            }
            println!(
                "{ref_col:<60} {type_col:<14} {size_col:>10}  {dig:.<24}",
                ref_col = "REFERENCE",
                type_col = "TYPE",
                size_col = "SIZE",
                dig = "DIGEST",
            );
            for r in &rows {
                println!(
                    "{ref_col:<60} {type_col:<14} {size_col:>10}  {dig}",
                    ref_col = truncate_for_column(&r.reference, 60),
                    type_col = r.umf_type.as_deref().unwrap_or("?"),
                    size_col = layout_human_bytes(r.size_bytes),
                    dig = &r.digest[..r.digest.len().min(24)],
                );
            }
        }
        ImagesFormat::Json => {
            let json = serde_json::to_string_pretty(&rows)?;
            println!("{json}");
        }
    }
    Ok(())
}

fn images_remove(
    layout: &ImageLayout,
    references: &[String],
    prune: bool,
) -> Result<(), CliLayoutError> {
    let mut removed_any = false;
    for r in references {
        if layout.remove_ref(r)? {
            println!("Untagged: {r}");
            removed_any = true;
        } else {
            eprintln!("warning: ref not in layout: {r}");
        }
    }
    if prune {
        report_prune(layout)?;
    } else if removed_any {
        println!("(blobs not pruned; pass --prune to GC unreachable blobs)");
    }
    Ok(())
}

fn images_prune_only(layout: &ImageLayout) -> Result<(), CliLayoutError> {
    report_prune(layout)
}

fn report_prune(layout: &ImageLayout) -> Result<(), CliLayoutError> {
    let (n, bytes) = layout.prune_blobs()?;
    if n == 0 {
        println!("(no unreachable blobs)");
    } else {
        println!(
            "Pruned {n} blob(s), {} freed",
            layout_human_bytes_u64(bytes),
        );
    }
    Ok(())
}

fn run_push_subcommand(
    reference: &str,
    insecure_registry: bool,
    username: Option<&str>,
    password_stdin: bool,
    layout_dir: Option<&Path>,
) -> Result<(), CliLayoutError> {
    let layout_dir = resolve_layout_dir(layout_dir)?;
    let layout = ImageLayout::init(&layout_dir)?;

    if layout.lookup_ref(reference)?.is_none() {
        return Err(CliLayoutError::RefNotFound(reference.to_string()));
    }

    let parsed_ref: Reference =
        reference
            .parse()
            .map_err(|err: oci_client::ParseError| CliLayoutError::BadReference {
                reference: reference.to_string(),
                err,
            })?;

    let credentials = layout_credential_override(username, password_stdin)?;
    let auth = resolve_auth_for(Some(parsed_ref.registry()), &credentials);
    let client = registry_client_for(&parsed_ref, insecure_registry);

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(client.push(&parsed_ref, reference, &layout, &auth))?;
    println!("Pushed {reference}");
    Ok(())
}

fn run_pull_subcommand(
    reference: &str,
    insecure_registry: bool,
    username: Option<&str>,
    password_stdin: bool,
    layout_dir: Option<&Path>,
) -> Result<(), CliLayoutError> {
    let layout_dir = resolve_layout_dir(layout_dir)?;
    let layout = ImageLayout::init(&layout_dir)?;

    let parsed_ref: Reference =
        reference
            .parse()
            .map_err(|err: oci_client::ParseError| CliLayoutError::BadReference {
                reference: reference.to_string(),
                err,
            })?;

    let credentials = layout_credential_override(username, password_stdin)?;
    let auth = resolve_auth_for(Some(parsed_ref.registry()), &credentials);
    let client = registry_client_for(&parsed_ref, insecure_registry);

    let rt = tokio::runtime::Runtime::new()?;
    let entry = rt.block_on(client.pull(&parsed_ref, &auth, &layout))?;
    println!(
        "Pulled {reference} -> {digest} ({} bytes)",
        entry.size,
        digest = entry.digest,
    );
    Ok(())
}

fn truncate_for_column(s: &str, width: usize) -> String {
    if s.len() <= width {
        s.to_string()
    } else {
        format!("{}…", &s[..width.saturating_sub(1)])
    }
}

fn layout_human_bytes(bytes: i64) -> String {
    layout_human_bytes_u64(bytes.max(0) as u64)
}

fn layout_human_bytes_u64(bytes: u64) -> String {
    let b = bytes as f64;
    const KI: f64 = 1024.0;
    const MI: f64 = KI * 1024.0;
    const GI: f64 = MI * 1024.0;
    if b >= GI {
        format!("{:.2} Gi", b / GI)
    } else if b >= MI {
        format!("{:.2} Mi", b / MI)
    } else if b >= KI {
        format!("{:.2} Ki", b / KI)
    } else {
        format!("{bytes} B")
    }
}

// ── `umf save / load` (OCI archive) ─────────────────────────────────────────

#[derive(Debug, Error)]
enum CliArchiveError {
    #[error("layout dir: {0}")]
    LayoutDir(String),
    #[error("archive: {0}")]
    Archive(#[from] umf_oci::archive::ArchiveError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

fn run_save(
    references: &[String],
    output: &Path,
    layout_dir: Option<&Path>,
) -> Result<(), CliArchiveError> {
    let layout_dir = match layout_dir {
        Some(p) => p.to_path_buf(),
        None => default_layout_dir_for_layout()
            .map_err(|e| CliArchiveError::LayoutDir(e.to_string()))?,
    };
    let layout = ImageLayout::init(&layout_dir)
        .map_err(|e| CliArchiveError::Archive(umf_oci::archive::ArchiveError::Registry(e)))?;

    if output == Path::new("-") {
        let stdout = std::io::stdout();
        let handle = stdout.lock();
        umf_oci::archive::save_to_writer(&layout, references, handle)?;
    } else {
        let file = std::fs::File::create(output)?;
        let buffered = std::io::BufWriter::new(file);
        umf_oci::archive::save_to_writer(&layout, references, buffered)?;
    }
    eprintln!(
        "Saved {} ref(s) to {}",
        references.len(),
        if output == Path::new("-") {
            "<stdout>".to_string()
        } else {
            output.display().to_string()
        },
    );
    Ok(())
}

fn run_load(
    input: &Path,
    overwrite: bool,
    layout_dir: Option<&Path>,
) -> Result<(), CliArchiveError> {
    let layout_dir = match layout_dir {
        Some(p) => p.to_path_buf(),
        None => default_layout_dir_for_layout()
            .map_err(|e| CliArchiveError::LayoutDir(e.to_string()))?,
    };
    let layout = ImageLayout::init(&layout_dir)
        .map_err(|e| CliArchiveError::Archive(umf_oci::archive::ArchiveError::Registry(e)))?;

    let loaded = if input == Path::new("-") {
        let stdin = std::io::stdin();
        let handle = stdin.lock();
        umf_oci::archive::load_from_reader(&layout, handle, overwrite)?
    } else {
        let file = std::fs::File::open(input)?;
        let buffered = std::io::BufReader::new(file);
        umf_oci::archive::load_from_reader(&layout, buffered, overwrite)?
    };

    if loaded.is_empty() {
        eprintln!("(archive carried no tagged refs to merge)");
    } else {
        eprintln!("Loaded {} ref(s):", loaded.len());
        for r in &loaded {
            eprintln!("  {r}");
        }
    }
    Ok(())
}

// ── `umf debug build` ───────────────────────────────────────────────────────

#[derive(Debug, Error)]
enum CliDebugError {
    #[error("read recipe {path}: {err}")]
    ReadFile { path: String, err: std::io::Error },
    #[error("parse error in {0}")]
    Parse(String),
    #[error("invalid --break-on `{spec}`: {reason}")]
    BadBreakOn { spec: String, reason: String },
    #[error("registry: {0}")]
    Registry(#[from] umf_oci::registry::RegistryError),
    #[error("build: {0}")]
    EngineBuild(#[from] umf_builder::engine_build::EngineBuildError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

struct DebugBuildArgs<'a> {
    path: &'a Path,
    tag: &'a str,
    layout_dir_override: Option<&'a Path>,
    break_on: Option<&'a str>,
}

fn run_debug_build(args: DebugBuildArgs<'_>) -> Result<(), CliDebugError> {
    let source = std::fs::read_to_string(args.path).map_err(|err| CliDebugError::ReadFile {
        path: args.path.display().to_string(),
        err,
    })?;
    let source_name = args.path.display().to_string();
    let ast = match umf_parser::parse(&source) {
        Ok(ast) => ast,
        Err(diags) => {
            let mut stderr = std::io::stderr().lock();
            for d in &diags {
                let _ = umf_parser::diagnostics::report(d, &mut stderr, &source_name, &source);
            }
            return Err(CliDebugError::Parse(source_name));
        }
    };

    // Per-debug layout dir — a tempdir keeps production caches
    // pristine. Operators who want to inspect the staging tree pass
    // an explicit --layout-dir.
    let (layout_dir, _layout_guard) = match args.layout_dir_override {
        Some(p) => (p.to_path_buf(), None),
        None => {
            let td = tempfile::tempdir()?;
            (td.path().to_path_buf(), Some(td))
        }
    };
    let layout = ImageLayout::init(&layout_dir)?;

    let context_dir = args
        .path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let initial_breakpoints = parse_break_on(args.break_on)?;

    let hook = std::sync::Arc::new(ReplHook::new(initial_breakpoints));
    let engine_options = umf_builder::engine_build::EngineBuildOptions {
        hook: Some(hook.clone() as umf_engine::SharedHook),
        ..umf_builder::engine_build::EngineBuildOptions::default()
    };

    let rt = tokio::runtime::Runtime::new()?;
    eprintln!(
        "umf debug build: {}\n  layout: {}\n  (commands: [c]ontinue / [s]tep / [i]nspect / [b]reakpoint / [q]uit)\n",
        args.path.display(),
        layout_dir.display(),
    );

    let result = rt.block_on(umf_builder::engine_build::build(
        &layout,
        &context_dir,
        &ast,
        args.tag,
        &engine_options,
    ));

    hook.build_finished();

    match result {
        Ok(entry) => {
            eprintln!(
                "\numf debug build: completed.\n  manifest: {}\n  tag: {}",
                entry.digest, args.tag,
            );
            Ok(())
        }
        Err(umf_builder::engine_build::EngineBuildError::Engine(
            umf_engine::EngineError::BuildAborted {
                stage_index,
                step_index,
            },
        )) => {
            eprintln!("\numf debug build: aborted at stage {stage_index}, step {step_index}.",);
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

fn parse_break_on(spec: Option<&str>) -> Result<std::collections::BTreeSet<u32>, CliDebugError> {
    let Some(spec) = spec else {
        return Ok(std::collections::BTreeSet::new());
    };
    let mut out = std::collections::BTreeSet::new();
    for part in spec.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let n: u32 = part.parse().map_err(|_| CliDebugError::BadBreakOn {
            spec: spec.to_string(),
            reason: format!("{part:?} is not a step index"),
        })?;
        if n == 0 {
            return Err(CliDebugError::BadBreakOn {
                spec: spec.to_string(),
                reason: "step indices are 1-based; 0 is not valid".into(),
            });
        }
        out.insert(n);
    }
    Ok(out)
}

/// Interactive REPL hook installed by `umf debug build`. State is
/// behind a Mutex so the (sync) BuildHook callbacks can read/write
/// without unsafe.
#[derive(Debug)]
struct ReplHook {
    state: std::sync::Mutex<ReplState>,
}

#[derive(Debug)]
struct ReplState {
    breakpoints: std::collections::BTreeSet<u32>,
    /// `true` ⇒ the next `before_step` will halt the REPL.
    pause_next: bool,
}

impl ReplHook {
    fn new(breakpoints: std::collections::BTreeSet<u32>) -> Self {
        Self {
            state: std::sync::Mutex::new(ReplState {
                breakpoints,
                pause_next: true, // halt before the first step
            }),
        }
    }

    fn build_finished(&self) {
        eprintln!("\numf debug build: session ended.");
    }
}

impl umf_engine::BuildHook for ReplHook {
    fn before_step(&self, info: &umf_engine::StepInfo) -> umf_engine::HookAction {
        // Quick read: do we even pause here?
        {
            let s = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let breakpoint_hit = s.breakpoints.contains(&info.step_index);
            if !s.pause_next && !breakpoint_hit {
                return umf_engine::HookAction::Continue;
            }
        }
        eprintln!(
            "\n[stage {}/{} step {}/{}] {}",
            info.stage_index, info.stage_total, info.step_index, info.step_total, info.description,
        );
        loop {
            eprint!("(umf-debug) > ");
            let _ = std::io::Write::flush(&mut std::io::stderr());
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_err() {
                eprintln!();
                return umf_engine::HookAction::Abort;
            }
            let cmd = line.trim();
            let mut s = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match cmd {
                "" | "c" | "continue" => {
                    // Run until next breakpoint (or end if none).
                    s.pause_next = false;
                    return umf_engine::HookAction::Continue;
                }
                "s" | "step" => {
                    // Pause again before the next step.
                    s.pause_next = true;
                    return umf_engine::HookAction::Continue;
                }
                "i" | "inspect" => {
                    eprintln!(
                        "  stage {}/{}, step {}/{}, kind: {:?}",
                        info.stage_index,
                        info.stage_total,
                        info.step_index,
                        info.step_total,
                        info.kind,
                    );
                    eprintln!("  directive: {}", info.description);
                    if s.breakpoints.is_empty() {
                        eprintln!("  breakpoints: (none)");
                    } else {
                        eprintln!(
                            "  breakpoints: {}",
                            s.breakpoints
                                .iter()
                                .map(u32::to_string)
                                .collect::<Vec<_>>()
                                .join(", "),
                        );
                    }
                    // Loop back to the prompt without advancing the build.
                }
                "q" | "quit" => {
                    return umf_engine::HookAction::Abort;
                }
                _ if cmd.starts_with("b ") || cmd.starts_with("breakpoint ") => {
                    let rest = cmd.split_whitespace().nth(1).unwrap_or("");
                    if rest == "list" {
                        if s.breakpoints.is_empty() {
                            eprintln!("  no breakpoints");
                        } else {
                            for bp in &s.breakpoints {
                                eprintln!("  - {bp}");
                            }
                        }
                    } else if rest == "clear" {
                        s.breakpoints.clear();
                        eprintln!("  breakpoints cleared");
                    } else if let Ok(n) = rest.parse::<u32>() {
                        s.breakpoints.insert(n);
                        eprintln!("  breakpoint set: step {n}");
                    } else {
                        eprintln!("  unknown breakpoint command: {rest:?}");
                    }
                }
                _ => {
                    eprintln!(
                        "  unknown command {cmd:?}. valid: c|continue, s|step, i|inspect, b <N>|b list|b clear, q|quit",
                    );
                }
            }
        }
    }

    fn after_step(&self, _info: &umf_engine::StepInfo) {}
}

// ── `umf bench` ─────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
enum CliBenchError {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("could not locate the umf binary to drive the bench: {0}")]
    LocateBinary(std::io::Error),
    #[error("`umf build` failed during run {run}: {message}")]
    BuildFailed { run: String, message: String },
    #[error("could not parse metrics JSON from run {run}: {err}")]
    ParseMetrics { run: String, err: serde_json::Error },
    #[error("serialise bench report: {0}")]
    SerialiseReport(#[from] serde_json::Error),
}

struct BenchArgs<'a> {
    path: &'a Path,
    runs: usize,
    warmup: usize,
    cold_only: bool,
    format: BenchFormat,
    layout_dir_override: Option<&'a Path>,
    tag: &'a str,
}

fn run_bench(args: BenchArgs<'_>) -> Result<(), CliBenchError> {
    let umf_bin = std::env::current_exe().map_err(CliBenchError::LocateBinary)?;

    // Per-bench working dir. When the caller passes --layout-dir, we
    // use it as the parent and create the per-run metrics + layout
    // dirs inside; otherwise a tempdir keeps production caches
    // pristine.
    let workspace = match args.layout_dir_override {
        Some(p) => p.to_path_buf(),
        None => tempfile::tempdir()?.keep(),
    };
    let layout_dir = workspace.join("layout");
    std::fs::create_dir_all(&layout_dir)?;
    let metrics_dir = workspace.join("metrics");
    std::fs::create_dir_all(&metrics_dir)?;

    eprintln!(
        "bench: working dir {} ({} warmup, {} measured run(s){})",
        workspace.display(),
        args.warmup,
        args.runs,
        if args.cold_only { ", cold-only" } else { "" },
    );

    // Cold run — clean cache before the first invocation.
    purge_layout(&layout_dir)?;
    let cold = run_one_bench_iteration(
        &umf_bin,
        args.path,
        &layout_dir,
        &metrics_dir,
        args.tag,
        "cold",
    )?;

    // Warmup runs are dropped (their metrics still get saved for
    // debugging but they don't enter the aggregate).
    for i in 0..args.warmup {
        let label = format!("warmup-{}", i + 1);
        let _ = run_one_bench_iteration(
            &umf_bin,
            args.path,
            &layout_dir,
            &metrics_dir,
            args.tag,
            &label,
        )?;
    }

    // Measurement runs.
    let mut warm_runs = Vec::with_capacity(if args.cold_only { 0 } else { args.runs });
    if !args.cold_only {
        for i in 0..args.runs {
            let label = format!("warm-{}", i + 1);
            let m = run_one_bench_iteration(
                &umf_bin,
                args.path,
                &layout_dir,
                &metrics_dir,
                args.tag,
                &label,
            )?;
            warm_runs.push(m);
        }
    }

    let report = umf_builder::bench::BenchReport::aggregate(
        args.path.display().to_string(),
        args.warmup,
        Some(cold),
        warm_runs,
    );

    match args.format {
        BenchFormat::Text => eprint!("{}", report.render_text()),
        BenchFormat::Json => {
            let json = serde_json::to_string_pretty(&report)?;
            println!("{json}");
        }
    }
    Ok(())
}

/// Wipe a layout directory between cold-cache runs. Preserves the
/// directory itself (so subsequent runs find it where they expect).
fn purge_layout(layout_dir: &Path) -> Result<(), CliBenchError> {
    if layout_dir.exists() {
        std::fs::remove_dir_all(layout_dir)?;
    }
    std::fs::create_dir_all(layout_dir)?;
    Ok(())
}

/// Drive one bench iteration: spawn the umf binary as `umf build
/// --metrics=json --metrics-output=<path> ...`, wait, parse the
/// emitted metrics file.
fn run_one_bench_iteration(
    umf_bin: &Path,
    recipe: &Path,
    layout_dir: &Path,
    metrics_dir: &Path,
    tag: &str,
    label: &str,
) -> Result<umf_builder::metrics::BuildMetrics, CliBenchError> {
    let metrics_path = metrics_dir.join(format!("{label}.json"));
    let output = std::process::Command::new(umf_bin)
        .arg("--trace-level=warn")
        .arg("build")
        .arg("--metrics=json")
        .arg("--metrics-output")
        .arg(&metrics_path)
        .arg("--layout-dir")
        .arg(layout_dir)
        .arg("--tag")
        .arg(tag)
        .arg(recipe)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        return Err(CliBenchError::BuildFailed {
            run: label.to_string(),
            message: stderr.trim().to_string(),
        });
    }
    let bytes = std::fs::read(&metrics_path)?;
    serde_json::from_slice(&bytes).map_err(|err| CliBenchError::ParseMetrics {
        run: label.to_string(),
        err,
    })
}

// ── `umf inspect` ───────────────────────────────────────────────────────────

#[derive(Debug, Error)]
enum CliInspectError {
    #[error("layout dir: {0}")]
    LayoutDir(String),
    #[error("read password from stdin: {0}")]
    PasswordStdin(std::io::Error),
    #[error("--password-stdin requires --username")]
    PasswordStdinWithoutUsername,
    #[error("invalid OCI reference {reference:?}: {err}")]
    BadReference {
        reference: String,
        err: oci_client::ParseError,
    },
    #[error("registry: {0}")]
    Registry(#[from] RegistryError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("manifest / config JSON: {0}")]
    Json(#[from] serde_json::Error),
}

struct InspectArgs<'a> {
    reference: &'a str,
    format: InspectFormat,
    show_blobs: bool,
    layout_dir_override: Option<&'a Path>,
    insecure_registry: bool,
    username: Option<&'a str>,
    password_stdin: bool,
}

fn run_inspect(args: InspectArgs<'_>) -> Result<(), CliInspectError> {
    let layout_dir = match args.layout_dir_override {
        Some(p) => p.to_path_buf(),
        None => default_layout_dir_for_inspect()?,
    };
    let layout = ImageLayout::init(&layout_dir)?;
    info!(layout = %layout_dir.display(), "layout ready");

    let reference: Reference = args
        .reference
        .parse()
        .map_err(
            |err: oci_client::ParseError| CliInspectError::BadReference {
                reference: args.reference.to_string(),
                err,
            },
        )?;

    // Pull-on-miss using the same chain `umf run` / `umf build --push` use.
    if umf_builder::introspect::introspect(&layout, args.reference).is_err() {
        info!(reference = %reference, "image not in layout; pulling");
        let credentials = inspect_credential_override(args.username, args.password_stdin)?;
        let auth = resolve_auth_for(Some(reference.registry()), &credentials);
        let client = registry_client_for(&reference, args.insecure_registry);
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(client.pull(&reference, &auth, &layout))?;
    }

    let report = build_inspect_report(&layout, args.reference)?;
    match args.format {
        InspectFormat::Table => render_inspect_table(&report, args.show_blobs),
        InspectFormat::Json => {
            let json = serde_json::to_string_pretty(&report)?;
            println!("{json}");
        }
    }
    Ok(())
}

fn default_layout_dir_for_inspect() -> Result<PathBuf, CliInspectError> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("umf").join("oci-layout"));
    }
    let home = std::env::var("HOME")
        .map_err(|_| CliInspectError::LayoutDir("$HOME not set; pass --layout-dir".into()))?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("umf")
        .join("oci-layout"))
}

fn inspect_credential_override(
    username: Option<&str>,
    password_stdin: bool,
) -> Result<CredentialOverride, CliInspectError> {
    if password_stdin && username.is_none() {
        return Err(CliInspectError::PasswordStdinWithoutUsername);
    }
    let Some(user) = username else {
        return Ok(CredentialOverride::default());
    };
    let password = if password_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_line(&mut buf)
            .map_err(CliInspectError::PasswordStdin)?;
        Some(buf.trim_end_matches(['\r', '\n']).to_string())
    } else {
        None
    };
    Ok(CredentialOverride {
        username: Some(user.to_string()),
        password,
    })
}

/// Structured inspect report — what we serialise to JSON and use to
/// drive the table renderer. Lives in `main.rs` (rather than in a
/// library crate) because it's a CLI-shaped view of an OCI image
/// composed from `umf-builder::introspect` + raw manifest + raw
/// image-config reads. Other callers wouldn't reach for this shape.
#[derive(Debug, serde::Serialize)]
struct InspectReport {
    reference: String,
    manifest: ManifestSummary,
    target: TargetSummary,
    image: ImageMetadata,
    runtime: RuntimeConfig,
    layers: Vec<LayerSummary>,
    history: Vec<HistoryEntry>,
    labels: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, serde::Serialize)]
struct ManifestSummary {
    digest: String,
    schema_version: u8,
    media_type: Option<String>,
    config_digest: String,
    layer_count: usize,
}

#[derive(Debug, serde::Serialize)]
struct TargetSummary {
    kind: String,
    provenance: String,
    spec_version: Option<String>,
}

#[derive(Debug, Default, serde::Serialize)]
struct ImageMetadata {
    architecture: Option<String>,
    os: Option<String>,
    created: Option<String>,
    author: Option<String>,
}

#[derive(Debug, Default, serde::Serialize)]
struct RuntimeConfig {
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    env: Vec<String>,
    working_dir: Option<String>,
    user: Option<String>,
    exposed_ports: Vec<String>,
    volumes: Vec<String>,
    stop_signal: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct LayerSummary {
    index: usize,
    digest: String,
    media_type: String,
    size_bytes: i64,
    diff_id: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct HistoryEntry {
    created: Option<String>,
    created_by: Option<String>,
    author: Option<String>,
    comment: Option<String>,
    empty_layer: bool,
}

fn build_inspect_report(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<InspectReport, CliInspectError> {
    use oci_client::manifest::OciManifest;

    let profile = umf_builder::introspect::introspect(layout, ref_name)?;

    // Resolve manifest bytes; for image-index entries, pick the linux/amd64
    // child manifest the same way `umf-engine::bundle::Bundle::from_image`
    // does. Inspect doesn't unpack layers so this stays cheap.
    let entry = layout
        .lookup_ref(ref_name)?
        .ok_or_else(|| RegistryError::NotFound(ref_name.to_string()))?;
    let top_bytes = layout.read_blob(&entry.digest)?;
    let parsed: OciManifest = serde_json::from_slice(&top_bytes)?;
    let (manifest_digest, manifest_bytes) = match parsed {
        OciManifest::Image(_) => (entry.digest.clone(), top_bytes),
        OciManifest::ImageIndex(index) => {
            use oci_spec::image::{Arch, Os};
            let chosen = index
                .manifests
                .iter()
                .find(|m| {
                    m.platform.as_ref().is_some_and(|p| {
                        p.os == Os::Linux
                            && p.architecture == Arch::Amd64
                            && p.variant.as_deref().is_none_or(str::is_empty)
                    })
                })
                .or_else(|| index.manifests.first())
                .ok_or_else(|| {
                    RegistryError::InvalidLayout("image index has no manifests".into())
                })?;
            let child = layout.read_blob(&chosen.digest)?;
            (chosen.digest.clone(), child)
        }
    };
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;
    let config_bytes = layout.read_blob(&manifest.config.digest)?;
    let config: InspectImageConfig = serde_json::from_slice(&config_bytes).unwrap_or_default();

    let layers = manifest
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| LayerSummary {
            index: i,
            digest: l.digest.clone(),
            media_type: l.media_type.clone(),
            size_bytes: l.size,
            diff_id: config.rootfs.diff_ids.get(i).cloned(),
        })
        .collect();

    let history = config
        .history
        .iter()
        .map(|h| HistoryEntry {
            created: h.created.clone(),
            created_by: h.created_by.clone(),
            author: h.author.clone(),
            comment: h.comment.clone(),
            empty_layer: h.empty_layer.unwrap_or(false),
        })
        .collect();

    let spec_version = profile.labels.get(umf_core::label::SPEC_VERSION).cloned();

    let report = InspectReport {
        reference: ref_name.to_string(),
        manifest: ManifestSummary {
            digest: manifest_digest,
            schema_version: manifest.schema_version,
            media_type: manifest.media_type.clone(),
            config_digest: manifest.config.digest.clone(),
            layer_count: manifest.layers.len(),
        },
        target: TargetSummary {
            kind: format!("{:?}", profile.kind),
            provenance: format!("{:?}", profile.source),
            spec_version,
        },
        image: ImageMetadata {
            architecture: config.architecture.clone(),
            os: config.os.clone(),
            created: config.created.clone(),
            author: config.author.clone(),
        },
        runtime: RuntimeConfig {
            entrypoint: config.config.entrypoint.clone(),
            cmd: config.config.cmd.clone(),
            env: config.config.env.clone(),
            working_dir: nonempty(&config.config.working_dir),
            user: nonempty(&config.config.user),
            exposed_ports: config.config.exposed_ports.keys().cloned().collect(),
            volumes: config.config.volumes.keys().cloned().collect(),
            stop_signal: config.config.stop_signal.clone(),
        },
        layers,
        history,
        labels: profile.labels.clone(),
    };
    Ok(report)
}

fn nonempty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// Local mirror of the OCI image-config JSON shape — richer than what
/// `umf-engine::bundle` reads (we need user / exposed-ports / volumes /
/// stop-signal / history / labels for the inspect view).
#[derive(Debug, Default, serde::Deserialize)]
struct InspectImageConfig {
    #[serde(default)]
    architecture: Option<String>,
    #[serde(default)]
    os: Option<String>,
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    config: InspectContainerConfig,
    #[serde(default)]
    rootfs: InspectRootfs,
    #[serde(default)]
    history: Vec<InspectHistoryEntry>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct InspectContainerConfig {
    #[serde(default, rename = "User")]
    user: String,
    #[serde(default, rename = "Env")]
    env: Vec<String>,
    #[serde(default, rename = "Entrypoint")]
    entrypoint: Vec<String>,
    #[serde(default, rename = "Cmd")]
    cmd: Vec<String>,
    #[serde(default, rename = "WorkingDir")]
    working_dir: String,
    #[serde(default, rename = "ExposedPorts")]
    exposed_ports: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default, rename = "Volumes")]
    volumes: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default, rename = "StopSignal")]
    stop_signal: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct InspectRootfs {
    #[serde(default)]
    diff_ids: Vec<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct InspectHistoryEntry {
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    empty_layer: Option<bool>,
}

fn render_inspect_table(r: &InspectReport, show_blobs: bool) {
    println!("Reference: {}", r.reference);
    println!("Manifest:  {}", r.manifest.digest);
    println!(
        "Schema:    v{} ({})",
        r.manifest.schema_version,
        r.manifest.media_type.as_deref().unwrap_or("unknown"),
    );
    println!();
    println!(
        "Target type:  {} (from {})",
        r.target.kind, r.target.provenance
    );
    if let Some(spec) = &r.target.spec_version {
        println!("Spec version: {spec}");
    }
    println!();
    println!(
        "Architecture: {}",
        r.image.architecture.as_deref().unwrap_or("(unknown)"),
    );
    println!(
        "OS:           {}",
        r.image.os.as_deref().unwrap_or("(unknown)")
    );
    println!(
        "Created:      {}",
        r.image.created.as_deref().unwrap_or("(unset)")
    );
    println!(
        "Author:       {}",
        r.image.author.as_deref().unwrap_or("(unset)")
    );
    println!();
    println!("Runtime config:");
    println!(
        "  ENTRYPOINT  {}",
        if r.runtime.entrypoint.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.entrypoint.join(" ")
        },
    );
    println!(
        "  CMD         {}",
        if r.runtime.cmd.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.cmd.join(" ")
        },
    );
    if r.runtime.env.is_empty() {
        println!("  ENV         (none)");
    } else {
        println!("  ENV         {}", r.runtime.env[0]);
        for entry in &r.runtime.env[1..] {
            println!("              {entry}");
        }
    }
    println!(
        "  WORKDIR     {}",
        r.runtime.working_dir.as_deref().unwrap_or("(default)"),
    );
    println!(
        "  USER        {}",
        r.runtime.user.as_deref().unwrap_or("(default)")
    );
    println!(
        "  EXPOSE      {}",
        if r.runtime.exposed_ports.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.exposed_ports.join(", ")
        },
    );
    println!(
        "  VOLUME      {}",
        if r.runtime.volumes.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.volumes.join(", ")
        },
    );
    println!(
        "  STOPSIGNAL  {}",
        r.runtime.stop_signal.as_deref().unwrap_or("(default)"),
    );
    println!();
    println!("Layers ({}):", r.layers.len());
    for layer in &r.layers {
        if show_blobs {
            println!(
                "  [{:>2}] {} ({}B {})  diff: {}",
                layer.index,
                layer.digest,
                human_size(layer.size_bytes),
                short_media(&layer.media_type),
                layer.diff_id.as_deref().unwrap_or("(unknown)"),
            );
        } else {
            println!(
                "  [{:>2}] {}  {}B {}",
                layer.index,
                &layer.digest[..layer.digest.len().min(19)],
                human_size(layer.size_bytes),
                short_media(&layer.media_type),
            );
        }
    }
    println!();
    if !r.history.is_empty() {
        println!("History ({}):", r.history.len());
        for (i, h) in r.history.iter().enumerate() {
            let marker = if h.empty_layer { "·" } else { "✓" };
            println!(
                "  [{:>2}] {} {} {}",
                i,
                marker,
                h.created.as_deref().unwrap_or("(no time)"),
                h.created_by.as_deref().unwrap_or("(no command)"),
            );
        }
        println!();
    }
    println!("Labels ({}):", r.labels.len());
    let mut umf_labels: Vec<_> = r
        .labels
        .iter()
        .filter(|(k, _)| k.starts_with("org.imagilux.umf."))
        .collect();
    let mut other_labels: Vec<_> = r
        .labels
        .iter()
        .filter(|(k, _)| !k.starts_with("org.imagilux.umf."))
        .collect();
    umf_labels.sort_by(|a, b| a.0.cmp(b.0));
    other_labels.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in umf_labels.iter().chain(other_labels.iter()) {
        println!("  {k} = {v}");
    }
}

fn human_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    const KI: f64 = 1024.0;
    const MI: f64 = KI * 1024.0;
    const GI: f64 = MI * 1024.0;
    if bytes >= GI {
        format!("{:>6.2} Gi", bytes / GI)
    } else if bytes >= MI {
        format!("{:>6.2} Mi", bytes / MI)
    } else if bytes >= KI {
        format!("{:>6.2} Ki", bytes / KI)
    } else {
        format!("{bytes:>6}  ")
    }
}

fn short_media(m: &str) -> &str {
    // Trim the noisy `application/vnd.oci.image.layer.v1.tar+gzip`
    // shape to just the last segment for the compact view.
    m.rsplit('.').next().unwrap_or(m)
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
                    if !required.qemu && !required.kvm {
                        println!("  - nothing! (pure-Rust pipeline + umf-engine cover this build)");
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
    println!(
        "  container runtime: linked-in (umf-engine + libcontainer) \
         — always available; powers both `umf build` and `umf run` \
         without any external container CLI",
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
    #[error("build: {0}")]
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
    metrics: MetricsFormat,
    metrics_output: Option<&'a Path>,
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

    let context_dir = args
        .path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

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

    let entry = rt.block_on(engine_build(
        layout,
        &context_dir,
        ast,
        tag,
        &engine_options,
    ))?;
    info!(
        manifest = %entry.digest,
        size = entry.size,
        "image registered in layout",
    );
    println!("Built {tag} -> {digest}", digest = entry.digest);

    let pushed_bytes = if args.push {
        let client = registry_client_for(&reference, args.insecure_registry);
        info!(reference = %tag, "pushing to registry");
        let override_ = build_credential_override(args.username, args.password_stdin)?;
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

// ── `umf run` ───────────────────────────────────────────────────────────────

/// Errors surfaced by `umf run`. Distinct from [`CliBuildError`] so the
/// run-path can report its own concerns (image not runnable, container
/// runtime failure, target mismatch) with target-appropriate diagnostics.
#[derive(Debug, Error)]
enum CliRunError {
    #[error("layout dir: {0}")]
    LayoutDir(String),
    #[error("read password from stdin: {0}")]
    PasswordStdin(std::io::Error),
    #[error("--password-stdin requires --username")]
    PasswordStdinWithoutUsername,
    #[error("invalid OCI reference {reference:?}: {err}")]
    BadReference {
        reference: String,
        err: oci_client::ParseError,
    },
    #[error("registry: {0}")]
    Registry(#[from] umf_oci::registry::RegistryError),
    #[error("engine: {0}")]
    Engine(#[from] umf_engine::EngineError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "{reference} is a {kind} artifact — `umf run` only supports container artifacts in \
         this release. VM / bootc / unikernel target support lands with #106 and #107 \
         (`--target=vm --vmm=qemu|ch`)."
    )]
    NotRunnableTarget { reference: String, kind: String },
    #[error(
        "{reference} is a {kind} component artifact (consumed by `FROM` / `ROOTFS` / \
         `BOOTLOADER` directives in downstream builds); it isn't intended to run \
         standalone."
    )]
    NotRunnableComponent { reference: String, kind: String },
    #[error("unknown --vmm backend `{0}` (supported: qemu, ch)")]
    UnknownVmmBackend(String),
    #[error(
        "--vmm requires --disk PATH (VM artifacts in the OCI layout are tracked as a follow-up)"
    )]
    VmmWithoutDisk,
    #[error("--disk only meaningful with --vmm=<backend>")]
    DiskWithoutVmm,
    #[error("invalid port forward `{spec}`: {reason}")]
    BadPortForward { spec: String, reason: String },
    #[error("vmm: {0}")]
    Vmm(#[from] umf_vmm::VmError),
}

/// Bundled `umf run` flags. Threaded through `run_run` to avoid a
/// many-argument function signature.
struct RunArgs<'a> {
    reference: &'a str,
    interactive: bool,
    env_overrides: &'a [String],
    entrypoint: Option<&'a str>,
    keep_bundle: bool,
    layout_dir_override: Option<&'a Path>,
    insecure_registry: bool,
    username: Option<&'a str>,
    password_stdin: bool,
    cmd: &'a [String],
    // VM-target flags (`--vmm`, `--disk`, ...) — only meaningful when
    // dispatching to the VM path. The reference may be the literal
    // `--disk` placeholder convention for now, until VM artifacts get
    // OCI-layout integration.
    vmm: Option<&'a str>,
    disk: Option<&'a Path>,
    firmware: Option<&'a Path>,
    memory: Option<u32>,
    cpus: Option<u32>,
    port_forwards: &'a [String],
    graphic: bool,
}

fn run_run(args: RunArgs<'_>) -> Result<i32, CliRunError> {
    // Fast paths: --vmm without --disk (and vice versa) are user errors
    // worth surfacing before we touch the filesystem.
    match (args.vmm, args.disk) {
        (Some(backend), None) if backend != "container" => {
            return Err(CliRunError::VmmWithoutDisk);
        }
        (None, Some(_)) => return Err(CliRunError::DiskWithoutVmm),
        _ => {}
    }

    // VM-target dispatch: explicit `--vmm` + `--disk` shortcut. Skips
    // OCI introspect entirely — disk images aren't OCI-cataloged yet.
    if let (Some(backend), Some(disk)) = (args.vmm, args.disk) {
        return run_vm(backend, disk, &args);
    }

    let layout_dir = match args.layout_dir_override {
        Some(p) => p.to_path_buf(),
        None => default_layout_dir_for_run()?,
    };
    let layout = ImageLayout::init(&layout_dir)?;
    info!(layout = %layout_dir.display(), "layout ready");

    // Resolve the image: try the layout first; pull from the implied
    // registry on miss. Pulling is async (oci-client); the rest of the
    // run path is sync (libcontainer waitpid).
    let reference: Reference = args
        .reference
        .parse()
        .map_err(|err: oci_client::ParseError| CliRunError::BadReference {
            reference: args.reference.to_string(),
            err,
        })?;

    if umf_builder::introspect::introspect(&layout, args.reference).is_err() {
        info!(reference = %reference, "image not in layout; pulling");
        let credentials = run_credential_override(args.username, args.password_stdin)?;
        let auth = resolve_auth_for(Some(reference.registry()), &credentials);
        let client = registry_client_for(&reference, args.insecure_registry);
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(client.pull(&reference, &auth, &layout))?;
    }

    // Now the image is in the layout. Introspect to find the target type.
    let profile = umf_builder::introspect::introspect(&layout, args.reference)?;
    dispatch_runnable(args.reference, &profile.kind)?;

    let options = umf_engine::RunOptions {
        entrypoint_override: args.entrypoint.map(|s| vec![s.to_string()]),
        cmd_override: if args.cmd.is_empty() {
            None
        } else {
            Some(args.cmd.to_vec())
        },
        env_overrides: args.env_overrides.to_vec(),
        interactive: args.interactive,
        keep_bundle: args.keep_bundle,
        ..umf_engine::RunOptions::default()
    };

    let result = umf_engine::run_image(&layout, args.reference, &options)?;
    if let Some(path) = result.bundle_path {
        eprintln!("bundle preserved at: {}", path.display());
    }
    Ok(result.exit_code.unwrap_or(1))
}

/// VM-target run: dispatch the requested backend with a `VmSpec`
/// assembled from the CLI flags. Both `qemu` and `ch` (Cloud
/// Hypervisor) are wired in; the trait abstraction in `umf-vmm`
/// keeps the dispatch site free of backend-specific code beyond
/// the constructor selection.
fn run_vm(backend: &str, disk: &Path, args: &RunArgs<'_>) -> Result<i32, CliRunError> {
    use umf_vmm::{
        BootSource, ControlMode, DisplayMode, VmRuntime, VmSpec,
        backends::{cloud_hypervisor::CloudHypervisorRuntime, qemu::QemuRuntime},
    };

    let mut port_forwards = Vec::with_capacity(args.port_forwards.len());
    for spec in args.port_forwards {
        port_forwards.push(parse_port_forward(spec)?);
    }

    let spec = VmSpec {
        boot: BootSource::Disk {
            path: disk.to_path_buf(),
            firmware: args.firmware.map(Path::to_path_buf),
        },
        memory_mib: args.memory.unwrap_or(1024),
        cpus: args.cpus.unwrap_or(2),
        kvm: true,
        display: if args.graphic {
            DisplayMode::Window
        } else {
            DisplayMode::None
        },
        port_forwards,
        control: ControlMode::Channel,
    };

    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async move {
        let runner: Box<dyn VmRuntime> = match backend {
            "qemu" => Box::new(QemuRuntime::default()),
            "ch" | "cloud-hypervisor" => Box::new(CloudHypervisorRuntime::default()),
            other => return Err(CliRunError::UnknownVmmBackend(other.to_string())),
        };
        let mut vm = runner.create(&spec).await?;
        runner.boot(&mut vm).await?;
        info!(backend = %backend, "VM running — Ctrl-C to shut down");
        // We don't install a signal handler in this PR; rely on the
        // child receiving SIGINT via the foreground process group when
        // the user Ctrl-Cs us. Signal-driven graceful shutdown via
        // tokio::signal lands as a follow-up (the abstraction is ready;
        // the wiring is just orthogonal to this scope).
        let exit = runner.wait(&mut vm).await?;
        Ok::<i32, CliRunError>(exit.unwrap_or(0))
    })
}

/// Parse `host:guest` or `host:guest/proto` (proto in {tcp, udp},
/// default tcp). Returns a `umf_vmm::PortForward`.
fn parse_port_forward(spec: &str) -> Result<umf_vmm::PortForward, CliRunError> {
    let (pair, tcp) = if let Some(stripped) = spec.strip_suffix("/tcp") {
        (stripped, true)
    } else if let Some(stripped) = spec.strip_suffix("/udp") {
        (stripped, false)
    } else {
        (spec, true)
    };
    let (host_s, guest_s) = pair
        .split_once(':')
        .ok_or_else(|| CliRunError::BadPortForward {
            spec: spec.to_string(),
            reason: "expected `host:guest`".into(),
        })?;
    let host_port = host_s
        .parse::<u16>()
        .map_err(|e| CliRunError::BadPortForward {
            spec: spec.to_string(),
            reason: format!("host port: {e}"),
        })?;
    let guest_port = guest_s
        .parse::<u16>()
        .map_err(|e| CliRunError::BadPortForward {
            spec: spec.to_string(),
            reason: format!("guest port: {e}"),
        })?;
    Ok(umf_vmm::PortForward {
        host_port,
        guest_port,
        tcp,
    })
}

/// Reject non-container artifacts up front with a target-aware diagnostic.
/// Container-shaped kinds (Container, KernelBuildEnv, and the lenient
/// Unknown bucket) fall through to the engine.
fn dispatch_runnable(reference: &str, kind: &umf_core::l0::L0Kind) -> Result<(), CliRunError> {
    use umf_core::l0::{L0Kind, Payload};
    match kind {
        L0Kind::Container | L0Kind::KernelBuildEnv | L0Kind::Unknown(_) | L0Kind::Scratch => Ok(()),
        L0Kind::Vm => Err(CliRunError::NotRunnableTarget {
            reference: reference.to_string(),
            kind: "VM".into(),
        }),
        L0Kind::Bootc => Err(CliRunError::NotRunnableTarget {
            reference: reference.to_string(),
            kind: "bootc".into(),
        }),
        L0Kind::Unikernel => Err(CliRunError::NotRunnableTarget {
            reference: reference.to_string(),
            kind: "unikernel".into(),
        }),
        L0Kind::Payload(p) => {
            let kind_str = match p {
                Payload::Kernel => "kernel",
                Payload::Rootfs => "rootfs",
                Payload::Bootloader => "bootloader",
                Payload::Firmware => "firmware",
            };
            Err(CliRunError::NotRunnableComponent {
                reference: reference.to_string(),
                kind: kind_str.into(),
            })
        }
    }
}

fn default_layout_dir_for_run() -> Result<PathBuf, CliRunError> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("umf").join("oci-layout"));
    }
    let home = std::env::var("HOME")
        .map_err(|_| CliRunError::LayoutDir("$HOME not set; pass --layout-dir".into()))?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("umf")
        .join("oci-layout"))
}

fn run_credential_override(
    username: Option<&str>,
    password_stdin: bool,
) -> Result<CredentialOverride, CliRunError> {
    if password_stdin && username.is_none() {
        return Err(CliRunError::PasswordStdinWithoutUsername);
    }
    let Some(user) = username else {
        return Ok(CredentialOverride::default());
    };
    let password = if password_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_line(&mut buf)
            .map_err(CliRunError::PasswordStdin)?;
        Some(buf.trim_end_matches(['\r', '\n']).to_string())
    } else {
        None
    };
    Ok(CredentialOverride {
        username: Some(user.to_string()),
        password,
    })
}
