//! UMF source → AST.
//!
//! Public entrypoint is [`parse`]. The pipeline is:
//!
//! 1. [`lexer::tokenize`] — byte stream → tokens
//! 2. [`grammar::parse`] — tokens → [`umf_core::ast::Ast`]
//! 3. [`validator::validate`] — structural / semantic checks over the AST
//!
//! Diagnostics from all three stages are aggregated and returned together so
//! tooling (LSPs, linters) can report multiple problems from one pass.
//!
//! Depends only on `umf-core` so the parser can be pulled into future tools
//! without dragging builder-side dependencies along.

use umf_core::ast::Ast;

pub mod diagnostics;
pub mod grammar;
pub mod lexer;
pub mod validator;

use diagnostics::Diagnostic;

/// Parse a UMF source string into an [`Ast`], running lex + grammar + semantic
/// validation.
///
/// All three phases' diagnostics are concatenated (lex first, then parse, then
/// validate). A successful return means the source is both syntactically *and*
/// structurally sound; a failed return contains every problem found across all
/// phases so a caller can render them all in one pass.
///
/// # Errors
/// Returns a non-empty `Vec<Diagnostic>` when the source contains any lexical,
/// grammatical, or semantic errors. Render each one with
/// [`diagnostics::report`].
#[tracing::instrument(level = "info", name = "umf.parse", skip(source), fields(source.bytes = source.len()))]
pub fn parse(source: &str) -> Result<Ast, Vec<Diagnostic>> {
    let (tokens, mut diagnostics) = lexer::tokenize(source);
    match grammar::parse(source, tokens) {
        Ok(ast) => {
            let mut val_errors = validator::validate(&ast);
            diagnostics.append(&mut val_errors);
            if diagnostics.is_empty() {
                Ok(ast)
            } else {
                Err(diagnostics)
            }
        }
        Err(mut parse_errors) => {
            diagnostics.append(&mut parse_errors);
            Err(diagnostics)
        }
    }
}
