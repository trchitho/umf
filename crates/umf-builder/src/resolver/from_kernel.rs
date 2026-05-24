//! FROM kernel resolver.
//!
//! In VM builds (FIRMWARE present), `FROM <ref>` references the kernel
//! artifact. Resolution mirrors [`crate::resolver::resolve_rootfs`] — same
//! OCI pull pipeline, same on-disk layout cache. The difference is a label
//! introspection step that rejects anything not marked
//! `org.imagilux.umf.type=kernel`.

use std::path::{Path, PathBuf};

use oci_client::Reference;
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, warn};
use umf_core::l0::{L0Kind, Payload};
use umf_oci::registry::auth::{CredentialOverride, resolve_auth_for};

use crate::introspect::introspect;
use umf_oci::registry::error::RegistryError;
use umf_oci::registry::{ImageLayout, RegistryClient};

/// Errors produced by the FROM kernel resolver.
#[derive(Debug, Error)]
pub enum FromKernelResolveError {
    /// The chain ran to the end without finding a usable kernel artifact.
    #[error("no kernel artifact found (tried {tried})")]
    NotFound {
        /// Comma-separated list of locations that were probed, in order.
        tried: String,
    },

    /// The reference didn't parse as a valid OCI reference.
    #[error("malformed OCI reference {ref_name:?}: {detail}")]
    MalformedRef {
        /// The offending input.
        ref_name: String,
        /// Underlying parse failure.
        detail: String,
    },

    /// The pulled artifact didn't carry the expected
    /// `org.imagilux.umf.type=kernel` label, or its manifest was empty.
    #[error("FROM artifact {ref_name:?} is not a kernel: {detail}")]
    MalformedArtifact {
        /// The artifact's ref name.
        ref_name: String,
        /// What went wrong.
        detail: String,
    },

    /// Registry / layout error.
    #[error("registry: {0}")]
    Registry(#[from] RegistryError),

    /// JSON decode of an OCI manifest.
    #[error("OCI manifest: {0}")]
    Json(#[from] serde_json::Error),

    /// Filesystem error.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// Resolved kernel artifact pulled via a VM build's `FROM` reference. The
/// `layers` paths point at the on-disk tarballs that, when unpacked in order
/// into a staging tree, expose `boot/vmlinuz-<release>` and
/// `lib/modules/<release>/`.
#[derive(Debug)]
pub struct FromKernelArtifact {
    /// Filesystem path(s) to the kernel artifact's layers, in extraction
    /// order. Always non-empty when the resolver returns `Ok`.
    pub layers: Vec<PathBuf>,
    /// Where the resolver found the kernel artifact.
    pub provenance: FromKernelProvenance,
    // Kept private so callers can't split the layer list from any backing
    // scratch storage. `None` for cache / override paths.
    _scratch: Option<TempDir>,
}

/// Provenance of a resolved FROM kernel artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FromKernelProvenance {
    /// The caller passed an explicit override path (test seam — there is no
    /// CLI flag exposing this).
    Override(PathBuf),
    /// Pulled fresh from a remote OCI registry into the layout cache.
    Registry(String),
    /// Already cached in the on-disk OCI image-layout — no network access.
    Cache(String),
}

/// Resolve a VM build's `FROM <ref>` as a kernel artifact. Resolution chain:
///
/// 1. `override_path` — when supplied, returns immediately with a single-layer
///    artifact (test/sovereign seam; no CLI flag is wired through to this).
/// 2. Cache — `registry_ref` (or `reference` directly) looked up in `layout`;
///    no network.
/// 3. Registry pull — only when a `registry` client is supplied.
///
/// Upstream source build (compile from kernel.org tarball) is the spec's
/// sovereignty endpoint but isn't wired here — the kernel-from-FROM path
/// expects an OCI artifact produced by a separate kernel-build pipeline.
pub async fn resolve_from_kernel(
    reference: &str,
    registry: Option<&RegistryClient>,
    layout: &ImageLayout,
    override_path: Option<&Path>,
    registry_ref: Option<&str>,
) -> Result<FromKernelArtifact, FromKernelResolveError> {
    if let Some(path) = override_path {
        debug!(path = %path.display(), "FROM kernel: using explicit override");
        if !path.is_file() {
            return Err(FromKernelResolveError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("FROM kernel override path {} not found", path.display()),
            )));
        }
        return Ok(FromKernelArtifact {
            layers: vec![path.to_path_buf()],
            provenance: FromKernelProvenance::Override(path.to_path_buf()),
            _scratch: None,
        });
    }

    let pull_ref = registry_ref.unwrap_or(reference);
    let oci_ref: Reference = pull_ref.parse().map_err(|e: oci_client::ParseError| {
        FromKernelResolveError::MalformedRef {
            ref_name: pull_ref.into(),
            detail: e.to_string(),
        }
    })?;
    let canonical = oci_ref.whole();

    let mut tried: Vec<String> = Vec::new();

    tried.push(format!("cache {canonical}"));
    if layout.lookup_ref(&canonical)?.is_some() {
        match read_from_kernel_from_cache(layout, &canonical) {
            Ok(art) => {
                debug!(ref_name = %canonical, "FROM kernel: cache hit");
                return Ok(art);
            }
            Err(err) => warn!(?err, "FROM kernel: cache read failed, continuing"),
        }
    }

    if let Some(client) = registry {
        tried.push(format!("registry {canonical}"));
        match try_from_kernel_registry(client, layout, &oci_ref).await {
            Ok(art) => {
                debug!(ref_name = %canonical, "FROM kernel: registry pull succeeded");
                return Ok(art);
            }
            Err(err) => warn!(?err, "FROM kernel: registry pull failed, continuing"),
        }
    } else {
        tried.push(format!("registry {canonical} (skipped — no client)"));
    }

    Err(FromKernelResolveError::NotFound {
        tried: tried.join(", "),
    })
}

async fn try_from_kernel_registry(
    client: &RegistryClient,
    layout: &ImageLayout,
    reference: &Reference,
) -> Result<FromKernelArtifact, FromKernelResolveError> {
    let auth = resolve_auth_for(Some(reference.registry()), &CredentialOverride::default());
    client.pull(reference, &auth, layout).await?;
    let mut art = read_from_kernel_from_cache(layout, &reference.whole())?;
    art.provenance = FromKernelProvenance::Registry(reference.whole());
    Ok(art)
}

fn read_from_kernel_from_cache(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<FromKernelArtifact, FromKernelResolveError> {
    let profile = introspect(layout, ref_name)?;
    if profile.kind != L0Kind::Payload(Payload::Kernel) {
        return Err(FromKernelResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: format!(
                "expected org.imagilux.umf.type=kernel, got {:?}",
                profile.kind
            ),
        });
    }

    let entry =
        layout
            .lookup_ref(ref_name)?
            .ok_or_else(|| FromKernelResolveError::MalformedArtifact {
                ref_name: ref_name.into(),
                detail: "ref vanished from layout during read".into(),
            })?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;
    if manifest.layers.is_empty() {
        return Err(FromKernelResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: "no layers in manifest".into(),
        });
    }
    let layers: Vec<PathBuf> = manifest
        .layers
        .iter()
        .map(|l| layout.blob_path(&l.digest))
        .collect::<Result<Vec<_>, _>>()
        .map_err(FromKernelResolveError::Registry)?;

    Ok(FromKernelArtifact {
        layers,
        provenance: FromKernelProvenance::Cache(ref_name.into()),
        _scratch: None,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[tokio::test]
    async fn from_kernel_override_short_circuits_chain() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let tarball = dir.path().join("custom-kernel.tar");
        fs::write(&tarball, b"fake-kernel-tarball").expect("seed");

        let art = resolve_from_kernel(
            "imagilux/kernel-linux:7.0",
            None,
            &layout,
            Some(&tarball),
            None,
        )
        .await
        .expect("resolve");

        assert_eq!(art.layers, vec![tarball.clone()]);
        assert_eq!(art.provenance, FromKernelProvenance::Override(tarball));
    }

    #[tokio::test]
    async fn from_kernel_override_missing_file_errors() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let missing = dir.path().join("nope.tar");
        let err = resolve_from_kernel(
            "imagilux/kernel-linux:7.0",
            None,
            &layout,
            Some(&missing),
            None,
        )
        .await
        .unwrap_err();
        match err {
            FromKernelResolveError::Io(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected Io NotFound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn from_kernel_malformed_oci_ref_rejected() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = resolve_from_kernel("kernel::7.0", None, &layout, None, None)
            .await
            .unwrap_err();
        match err {
            FromKernelResolveError::MalformedRef { ref_name, .. } => {
                assert_eq!(ref_name, "kernel::7.0");
            }
            other => panic!("expected MalformedRef, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn from_kernel_chain_exhausted_when_only_cache_lookups_supplied() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = resolve_from_kernel("imagilux/kernel-linux:7.0", None, &layout, None, None)
            .await
            .unwrap_err();
        match err {
            FromKernelResolveError::NotFound { tried } => {
                assert!(tried.contains("cache"), "expected cache attempt: {tried:?}");
                assert!(
                    tried.contains("registry"),
                    "expected registry attempt: {tried:?}",
                );
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    // (`rootfs_*_real_fetch` integration tests for live OCI pulls
    // against a public registry live in `crates/umf-builder/tests/`
    // rather than here; this `mod tests` is for offline-deterministic
    // unit tests that don't require network or credentials.)
}
