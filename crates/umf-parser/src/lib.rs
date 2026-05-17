//! UMF source → AST.
//!
//! Public entrypoint is [`parse`]. The pipeline is:
//!
//! 1. [`lexer::tokenize`] — byte stream → tokens
//! 2. [`grammar::parse`] — tokens → [`umf_core::ast::Ast`]
//!
//! Diagnostics from either stage are aggregated and returned together so
//! tooling (LSPs, linters) can report multiple problems from one pass.
//!
//! Depends only on `umf-core` so the parser can be pulled into future tools
//! without dragging builder-side dependencies along.

use umf_core::ast::Ast;

pub mod diagnostics;
pub mod grammar;
pub mod lexer;

use diagnostics::Diagnostic;

/// Parse a UMF source string into an [`Ast`].
///
/// On any lexical or grammatical error, returns the accumulated
/// [`Diagnostic`]s rather than a single `Error`. Lex and parse errors are
/// concatenated (lex errors first), so a caller can render all problems
/// from a single pass.
///
/// # Errors
/// Returns a non-empty `Vec<Diagnostic>` when the source contains any
/// lexical or grammatical errors. Each diagnostic carries the source span
/// of the offending tokens and a short summary; render with
/// [`diagnostics::report`].
pub fn parse(source: &str) -> Result<Ast, Vec<Diagnostic>> {
    let (tokens, mut lex_errors) = lexer::tokenize(source);
    match grammar::parse(source, tokens) {
        Ok(ast) if lex_errors.is_empty() => Ok(ast),
        Ok(_) => Err(lex_errors),
        Err(mut parse_errors) => {
            lex_errors.append(&mut parse_errors);
            Err(lex_errors)
        }
    }
}
