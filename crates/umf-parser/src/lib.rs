//! UMF source → AST.
//!
//! Owns the lexer, grammar, and diagnostics. Depends only on `umf-core`;
//! pulling the parser into a future LSP or linter does not drag builder
//! dependencies along for the ride.
//!
//! Scaffolding stage: [`parse`] returns an empty AST. The grammar lands
//! incrementally — see [`lexer`] and [`grammar`]. Diagnostics are already
//! available via the [`diagnostics`] module.

use umf_core::ast::Ast;
use umf_core::error::Result;

pub mod diagnostics;
pub mod grammar;
pub mod lexer;

/// Parse a UMF source string into an [`Ast`].
///
/// Placeholder implementation — returns an empty AST regardless of input.
///
/// # Errors
/// Never, at scaffolding stage. Once the grammar lands, returns
/// [`umf_core::Error`] for malformed input.
pub fn parse(_source: &str) -> Result<Ast> {
    Ok(Ast::default())
}
