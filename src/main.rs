//! `umf` CLI — entrypoint for the Universal Machine Format reference implementation.
//!
//! Subcommands wire `umf-parser` (source → AST) and `umf-builder` (AST → OCI
//! artifacts). `build` and `inspect` are still stubbed; `parse` exercises the
//! full lexer + grammar + validation pipeline and renders diagnostics via
//! ariadne. `parse --format=json` emits the AST as JSON for tooling.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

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
    /// Build a UMF source file into an OCI artifact.
    Build {
        /// Path to a `.umf` source file.
        path: PathBuf,
        /// Target platform in `os/arch` form (e.g. `linux/amd64`).
        #[arg(long)]
        platform: Option<String>,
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
        Command::Build { .. } => run_stub("build"),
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
