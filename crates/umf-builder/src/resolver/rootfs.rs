//! ROOTFS resolver.
//!
//! `ROOTFS <ref>` resolves to an OCI image — the same kind of artifact
//! any `FROM <ref>` line in a container recipe pulls. The distros'
//! own official images on the standard registries *are* the rootfs
//! sources; there is no per-distro CDN special-case. The resolver uses
//! the standard OCI distribution pipeline (oci-client + the on-disk
//! image-layout cache) for every distro equally — `alpine:3.21.0`,
//! `debian:bookworm`, `myorg/curated-rootfs:1.0` all flow through the
//! same code path.

use std::path::{Path, PathBuf};

use tempfile::TempDir;
use thiserror::Error;
use umf_core::architecture::Architecture;

use umf_oci::registry::error::RegistryError;
use umf_oci::registry::{ImageLayout, RegistryClient};

use super::{LayerResolve, Provenance, resolve_layers};

/// Errors produced by the ROOTFS resolver.
#[derive(Debug, Error)]
pub enum RootfsResolveError {
    /// The chain ran to the end without resolving the rootfs.
    #[error("rootfs not found (tried {tried})")]
    NotFound {
        /// Comma-separated list of locations that were probed, in order.
        tried: String,
    },

    /// The reference didn't parse as a valid OCI reference (the
    /// standard OCI distribution shape: `[registry/]name[:tag|@digest]`).
    #[error("malformed OCI reference {ref_name:?}: {detail}")]
    MalformedRef {
        /// The offending input.
        ref_name: String,
        /// Underlying parse failure.
        detail: String,
    },

    /// A pulled image's manifest doesn't carry any layers — nothing to
    /// extract.
    #[error("rootfs artifact {ref_name:?} is malformed: {detail}")]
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

/// Resolved rootfs: the OCI image layers (in extraction order) that
/// together make up the rootfs filesystem, plus provenance.
///
/// Multi-layer images are unpacked in manifest order. The single-layer
/// case (most public distro base images on the standard registries)
/// is the common path; multi-layer custom images work too, though OCI
/// `.wh.foo` whiteouts aren't currently honoured by the staging
/// unpack — fine for the rootfs publishing pattern that uses one
/// squashed layer, worth knowing for stacked custom images.
#[derive(Debug)]
pub struct RootfsArtifact {
    /// Filesystem path(s) to the rootfs tarball(s), in extraction order.
    /// Always non-empty when the resolver returns `Ok`.
    pub layers: Vec<PathBuf>,
    /// Where the resolver found the rootfs. Useful for logging and the
    /// build log.
    pub provenance: RootfsProvenance,
    // Kept private so callers can't accidentally split the path list
    // from any backing scratch storage. None for cache / override paths.
    _scratch: Option<TempDir>,
}

/// Provenance of a resolved rootfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootfsProvenance {
    /// The caller passed an explicit `--rootfs-tarball` path. One layer.
    Override(PathBuf),
    /// Pulled fresh from a remote OCI registry into the layout cache.
    Registry(String),
    /// Already cached in the on-disk OCI image-layout — no network access.
    Cache(String),
}

/// Resolve a `ROOTFS <ref>` reference. `<ref>` is an OCI reference of
/// the same shape `FROM` consumes — `alpine:3.21.0`,
/// `debian:bookworm`, `myorg/curated-rootfs:1.0`,
/// `registry.example.com/mirror/alpine:3.21.0@sha256:...`. Resolution:
///
/// 1. `override_path` — when supplied, returns immediately with a
///    single-layer artifact.
/// 2. `registry_ref` — explicit override for the OCI ref to pull (when
///    you want the directive to say `alpine:3.21` but the build to pull
///    from a private mirror). Defaults to the directive's value.
/// 3. Cache — the OCI ref looked up directly in the layout; no network.
/// 4. Registry pull — only when a `registry` client is also supplied.
///
/// Source-build fallback (debootstrap / equivalent for sovereign builds
/// without registry access) is not yet wired — the spec's
/// `registry → cache → source build` chain is two-thirds done here.
pub async fn resolve_rootfs(
    reference: &str,
    _architecture: Architecture,
    registry: Option<&RegistryClient>,
    layout: &ImageLayout,
    override_path: Option<&Path>,
    registry_ref: Option<&str>,
) -> Result<RootfsArtifact, RootfsResolveError> {
    resolve_layers::<RootfsResolver>(reference, registry, layout, override_path, registry_ref).await
}

/// Marker wiring the rootfs artifact/error/provenance types into the shared
/// [`resolve_layers`] ladder. Rootfs has no post-pull introspection check —
/// any OCI image with at least one layer is a valid rootfs — so it leaves
/// [`LayerResolve::post_pull_check`] at its no-op default.
struct RootfsResolver;

impl LayerResolve for RootfsResolver {
    type Artifact = RootfsArtifact;
    type Error = RootfsResolveError;
    const LABEL: &'static str = "rootfs";

    fn artifact(layers: Vec<PathBuf>, provenance: Provenance) -> Self::Artifact {
        RootfsArtifact {
            layers,
            provenance: match provenance {
                Provenance::Override(p) => RootfsProvenance::Override(p),
                Provenance::Registry(r) => RootfsProvenance::Registry(r),
                Provenance::Cache(r) => RootfsProvenance::Cache(r),
            },
            _scratch: None,
        }
    }

    fn malformed_ref(ref_name: String, detail: String) -> Self::Error {
        RootfsResolveError::MalformedRef { ref_name, detail }
    }

    fn malformed_artifact(ref_name: String, detail: String) -> Self::Error {
        RootfsResolveError::MalformedArtifact { ref_name, detail }
    }

    fn not_found(tried: String) -> Self::Error {
        RootfsResolveError::NotFound { tried }
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[tokio::test]
    async fn rootfs_override_short_circuits_chain() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let tarball = dir.path().join("custom-rootfs.tar.gz");
        fs::write(&tarball, b"fake-tarball-bytes").expect("seed");

        let art = resolve_rootfs(
            "alpine:3.21.0",
            Architecture::host(),
            None,
            &layout,
            Some(&tarball),
            None,
        )
        .await
        .expect("resolve");

        assert_eq!(art.layers, vec![tarball.clone()]);
        assert_eq!(art.provenance, RootfsProvenance::Override(tarball));
    }

    #[tokio::test]
    async fn rootfs_override_missing_file_errors() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let missing = dir.path().join("nope.tar.gz");

        let err = resolve_rootfs(
            "alpine:3.21.0",
            Architecture::host(),
            None,
            &layout,
            Some(&missing),
            None,
        )
        .await
        .unwrap_err();
        match err {
            RootfsResolveError::Io(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected Io NotFound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rootfs_malformed_oci_ref_rejected() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        // `alpine::3.21.0` has a double-colon → not a valid OCI ref.
        let err = resolve_rootfs(
            "alpine::3.21.0",
            Architecture::host(),
            None,
            &layout,
            None,
            None,
        )
        .await
        .unwrap_err();
        match err {
            RootfsResolveError::MalformedRef { ref_name, .. } => {
                assert_eq!(ref_name, "alpine::3.21.0");
            }
            other => panic!("expected MalformedRef, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rootfs_chain_exhausted_when_only_cache_lookups_supplied() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        // Valid OCI ref, but no registry client, no override, no cache
        // entry → the chain runs out and returns NotFound naming what
        // it tried.
        let err = resolve_rootfs(
            "alpine:3.21.0",
            Architecture::host(),
            None,
            &layout,
            None,
            None,
        )
        .await
        .unwrap_err();
        match err {
            RootfsResolveError::NotFound { tried } => {
                assert!(tried.contains("cache"), "expected cache attempt: {tried:?}");
                assert!(
                    tried.contains("registry"),
                    "expected registry attempt: {tried:?}",
                );
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rootfs_registry_ref_overrides_directive_value_for_pull() {
        // When `--rootfs-ref` is supplied, the resolver pulls *that* ref
        // even though the directive value is something else. Verified
        // here by checking the canonical ref appears in the error
        // message's `tried` list.
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        let err = resolve_rootfs(
            "alpine:3.21.0",
            Architecture::host(),
            None,
            &layout,
            None,
            Some("registry.example.invalid/private/curated:1.0"),
        )
        .await
        .unwrap_err();
        match err {
            RootfsResolveError::NotFound { tried } => {
                assert!(
                    tried.contains("registry.example.invalid/private/curated:1.0"),
                    "tried should reference the explicit --rootfs-ref: {tried:?}",
                );
                assert!(
                    !tried.contains("alpine:3.21.0"),
                    "directive value should be replaced by --rootfs-ref: {tried:?}",
                );
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }
}
