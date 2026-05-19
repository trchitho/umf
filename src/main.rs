//! `umf` CLI — entrypoint for the Universal Machine Format reference implementation.
//!
//! Subcommands wire `umf-parser` (source → AST) and `umf-builder` (AST → OCI
//! artifacts):
//!
//! * `umf parse` — exercises the full lexer + grammar + validation pipeline
//!   and renders diagnostics via ariadne. `--format=json` emits the AST as
//!   JSON for tooling.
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
use oci_client::secrets::RegistryAuth;
use thiserror::Error;
use tracing::info;
use tracing_subscriber::EnvFilter;
use umf_builder::registry::{ImageLayout, RegistryClient, RegistryError};
use umf_builder::runner::{ContainerRunner, RunnerError};
use umf_builder::stage::{
    BuildError, BuilderOptions, SecretInput, SecretSource, build_multi_stage,
};

/// Universal Machine Format command-line interface.
#[derive(Debug, Parser)]
#[command(name = "umf", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Parse a UMF source file and print the AST.
    Parse {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Output format for the parsed AST.
        #[arg(long, value_enum, default_value_t = ParseFormat::Pretty)]
        format: ParseFormat,
    },
    /// Build a UMF source file into an OCI artifact (container target).
    Build {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Reference under which the built image is registered (e.g.
        /// `registry.example.com/repo:tag`). The same value is used as the
        /// runtime image tag, so `docker run <tag>` works after the build.
        #[arg(long)]
        tag: String,
        /// Target platform in `os/arch` form (e.g. `linux/amd64`).
        #[arg(long)]
        platform: Option<String>,
        /// BuildKit secret in `id=<id>,src=<path>` or `id=<id>,env=<NAME>`
        /// form. Repeatable.
        #[arg(long, value_name = "SPEC")]
        secret: Vec<String>,
        /// Push the built image to the registry implied by `--tag`.
        #[arg(long)]
        push: bool,
        /// Override the OCI image-layout directory. Defaults to
        /// `$XDG_CACHE_HOME/umf/oci-layout` or `~/.cache/umf/oci-layout`.
        #[arg(long)]
        layout_dir: Option<PathBuf>,
        /// Allow plain-HTTP push (e.g. for a local `registry:2` running on
        /// `localhost:<port>`). Off by default.
        #[arg(long)]
        insecure_registry: bool,
    },
    /// Inspect a resolved OCI artifact's UMF labels and shape.
    Inspect {
        /// OCI reference (`registry/repo:tag` or `registry/repo@digest`).
        reference: String,
    },
}

/// AST output format for `umf parse`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ParseFormat {
    /// Pretty-printed Rust `Debug` representation (default; human-friendly).
    Pretty,
    /// JSON representation (machine-friendly; for tooling and IDEs).
    Json,
}

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();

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
        } => match run_build(
            &path,
            &tag,
            platform,
            &secret,
            push,
            layout_dir.as_deref(),
            insecure_registry,
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: {err}");
                ExitCode::FAILURE
            }
        },
        Command::Inspect { .. } => run_stub("inspect"),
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
            ParseFormat::Pretty => {
                println!("{ast:#?}");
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
    #[error("registry: {0}")]
    Registry(#[from] RegistryError),
    #[error("runtime: {0}")]
    Runner(#[from] RunnerError),
    #[error("build: {0}")]
    Build(#[from] BuildError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

#[allow(clippy::too_many_arguments)] // CLI surface; clarity > grouping
fn run_build(
    path: &Path,
    tag: &str,
    platform: Option<String>,
    secret_specs: &[String],
    push: bool,
    layout_dir_override: Option<&Path>,
    insecure_registry: bool,
) -> Result<(), CliBuildError> {
    let source = std::fs::read_to_string(path).map_err(|err| CliBuildError::ReadFile {
        path: path.display().to_string(),
        err,
    })?;
    let source_name = path.display().to_string();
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

    // Validate the tag now so we don't waste a multi-minute build on a typo.
    let reference: Reference = tag
        .parse()
        .map_err(|e: oci_client::ParseError| CliBuildError::InvalidTag(e.to_string()))?;

    let secrets = secret_specs
        .iter()
        .map(|s| parse_secret_spec(s).map_err(|e| CliBuildError::InvalidSecretSpec(s.clone(), e)))
        .collect::<Result<Vec<_>, _>>()?;

    let context_dir = path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    let layout_dir = match layout_dir_override {
        Some(p) => p.to_path_buf(),
        None => default_layout_dir()?,
    };
    let layout = ImageLayout::init(&layout_dir)?;
    info!(layout = %layout_dir.display(), "layout ready");

    let runner = ContainerRunner::detect()?;
    info!(runtime = runner.name(), binary = %runner.binary().display(), "runtime detected");

    let options = BuilderOptions {
        secrets,
        platform,
        keep_runtime_tag: true,
    };

    // We need a tokio runtime to drive the async builder; building the
    // runtime here keeps `main` synchronous and side-steps the
    // `#[tokio::main]` cascade through clap derive output.
    let rt = tokio::runtime::Runtime::new()?;
    let entry = rt.block_on(build_multi_stage(
        &runner,
        &layout,
        &context_dir,
        &ast,
        tag,
        &options,
    ))?;
    info!(
        manifest = %entry.digest,
        size = entry.size,
        "image registered in layout",
    );
    println!("Built {tag} -> {digest}", digest = entry.digest);

    if push {
        let client = registry_client_for(&reference, insecure_registry);
        info!(reference = %tag, "pushing to registry");
        rt.block_on(client.push(&reference, tag, &layout, &RegistryAuth::Anonymous))?;
        println!("Pushed {tag}");
    } else {
        println!(
            "Layout: {layout}\n(use --push to upload to the registry implied by --tag)",
            layout = layout_dir.display(),
        );
    }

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
