//! UMF abstract syntax tree.
//!
//! Owned by `umf-core` rather than `umf-parser` so that `umf-builder` can
//! consume ASTs without depending on `umf-parser` — the parser, future linters,
//! and a future LSP all produce this same shape.
//!
//! Scaffolding stage: only the top-level [`Ast`] placeholder exists. Concrete
//! directive node types (stages, build steps, runtime config) land with the
//! parser's first real grammar pass.

/// A parsed UMF source file.
///
/// Placeholder — will hold the list of stages, each stage's directives, and
/// per-stage metadata once the grammar is in.
#[derive(Debug, Default, Clone)]
pub struct Ast;
