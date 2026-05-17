//! `umf` CLI — entrypoint for the Universal Machine Format reference implementation.
//!
//! Subcommands wire `umf-parser` (source → AST) and `umf-builder` (AST → OCI
//! artifacts). At scaffolding stage `build` and `inspect` return a not-yet-
//! implemented error; `parse` exercises the (empty) grammar end-to-end against
//! a real file.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;
use umf_core::Error;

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

    let result: Result<(), Error> = match cli.command {
        Command::Parse { path } => match std::fs::read_to_string(&path) {
            Ok(source) => umf_parser::parse(&source).map(|ast| {
                println!("{ast:#?}");
            }),
            Err(io_err) => {
                eprintln!("error: cannot read {}: {io_err}", path.display());
                return ExitCode::FAILURE;
            }
        },
        Command::Build { .. } => Err(Error::NotImplemented("build subcommand")),
        Command::Inspect { .. } => Err(Error::NotImplemented("inspect subcommand")),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
