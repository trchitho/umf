//! Shared types for the UMF reference implementation.
//!
//! This crate hosts the AST, error type, target enum, and `org.imagilux.umf.*`
//! OCI label namespace constants. It has no external IO. Both `umf-parser` and
//! `umf-builder` depend on this crate and nothing more — keeping the dependency
//! graph a strict tree with the AST as the shared contract.

pub mod architecture;
pub mod ast;
pub mod error;
pub mod l0;
pub mod label;
pub mod target;
pub mod types;

/// Convenience re-exports of the crate-wide [`Error`] and [`Result`] types.
pub use error::{Error, Result};
