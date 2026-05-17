//! `umf` CLI — entrypoint for the Universal Machine Format reference implementation.
//!
//! Subcommands wire `umf-parser` (source → AST) and `umf-builder` (AST → OCI
//! artifacts). `build` and `inspect` are still stubbed; `parse` now exercises
//! the full lexer + grammar pipeline and renders diagnostics via ariadne.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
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

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let cli = Cli::parse();

    match cli.command {
        Command::Parse { path } => run_parse(&path),
        Command::Build { .. } => run_stub("build"),
        Command::Inspect { .. } => run_stub("inspect"),
    }
}

fn run_parse(path: &Path) -> ExitCode {
    let source = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(io_err) => {
            eprintln!("error: cannot read {}: {io_err}", path.display());
            return ExitCode::FAILURE;
        }
    };
    let source_name = path.display().to_string();
    match umf_parser::parse(&source) {
        Ok(ast) => {
            println!("{ast:#?}");
            ExitCode::SUCCESS
        }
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
