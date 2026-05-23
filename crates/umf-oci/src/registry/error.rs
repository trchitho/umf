//! Errors produced by the registry client and the on-disk image-layout cache.

use thiserror::Error;

/// Errors produced by the registry client and the on-disk image-layout cache.
#[derive(Debug, Error)]
pub enum RegistryError {
    /// Underlying OCI distribution transport error.
    #[error("OCI distribution: {0}")]
    Distribution(#[from] oci_client::errors::OciDistributionError),

    /// Failed to parse a registry reference (`registry/repo:tag@digest`).
    #[error("invalid reference: {0}")]
    Reference(#[from] oci_client::ParseError),

    /// File-system I/O against the on-disk layout.
    #[error("image layout I/O: {0}")]
    Io(#[from] std::io::Error),

    /// JSON encode / decode of an OCI manifest or index document.
    #[error("OCI document: {0}")]
    Json(#[from] serde_json::Error),

    /// A blob's sha256 did not match the expected digest.
    #[error("digest mismatch: expected {expected}, found {found}")]
    DigestMismatch {
        /// The digest declared by the manifest or registry response.
        expected: String,
        /// The digest computed locally over the received bytes.
        found: String,
    },

    /// The on-disk layout failed an OCI image-layout invariant.
    #[error("invalid OCI image layout: {0}")]
    InvalidLayout(String),

    /// The named reference is not present in the local layout's `index.json`.
    #[error("reference not found in layout: {0}")]
    NotFound(String),

    /// A digest was not in the `algo:hex` form required by the spec.
    #[error("malformed digest: {0}")]
    MalformedDigest(String),

    /// The HTTP `Content-Type` returned for a pushed manifest was not a valid header value.
    #[error("invalid header value: {0}")]
    InvalidHeader(#[from] http::header::InvalidHeaderValue),
}
