//! Crate-wide error type.

/// Errors emitted across the UMF reference implementation.
///
/// At scaffolding stage this carries only [`Error::NotImplemented`]; subsystem-
/// specific variants get added as their owning module gains real behavior.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A code path is reachable but not yet implemented.
    #[error("not yet implemented: {0}")]
    NotImplemented(&'static str),
}

/// Convenience alias for `std::result::Result<T, Error>`.
pub type Result<T, E = Error> = std::result::Result<T, E>;
