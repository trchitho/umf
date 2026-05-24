//! `umf parse` — exercise the full lexer + grammar + validation
//! pipeline and render the AST as a table, JSON, or Rust `Debug`.

use std::path::Path;
use std::process::ExitCode;

use crate::cli::ParseFormat;

/// Parse `path` and print the AST in the requested `format`. Renders
/// ariadne diagnostics to stderr and returns `FAILURE` on parse error.
pub(crate) fn run_parse(path: &Path, format: ParseFormat) -> ExitCode {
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
                print!("{}", crate::render::render_ast(&ast, path));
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
