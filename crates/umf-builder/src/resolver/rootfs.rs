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

use oci_client::Reference;
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, warn};
use umf_core::architecture::Architecture;
use umf_oci::registry::auth::{CredentialOverride, resolve_auth_for};

use umf_oci::registry::error::RegistryError;
use umf_oci::registry::{ImageLayout, RegistryClient};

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
    if let Some(path) = override_path {
        debug!(path = %path.display(), "rootfs: using explicit override");
        if !path.is_file() {
            return Err(RootfsResolveError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("rootfs override path {} not found", path.display()),
            )));
        }
        return Ok(RootfsArtifact {
            layers: vec![path.to_path_buf()],
            provenance: RootfsProvenance::Override(path.to_path_buf()),
            _scratch: None,
        });
    }

    // OCI ref to pull = explicit `--rootfs-ref` if supplied, else the
    // directive value (`alpine:3.21.0`, `debian:bookworm`, …).
    let pull_ref = registry_ref.unwrap_or(reference);
    let oci_ref: Reference =
        pull_ref.parse().map_err(
            |e: oci_client::ParseError| RootfsResolveError::MalformedRef {
                ref_name: pull_ref.into(),
                detail: e.to_string(),
            },
        )?;
    let canonical = oci_ref.whole();

    let mut tried: Vec<String> = Vec::new();

    // 1. Cache — check the on-disk image-layout first; no network.
    tried.push(format!("cache {canonical}"));
    if layout.lookup_ref(&canonical)?.is_some() {
        match read_rootfs_layers_from_cache(layout, &canonical) {
            Ok(art) => {
                debug!(ref_name = %canonical, "rootfs: cache hit");
                return Ok(art);
            }
            Err(err) => warn!(?err, "rootfs: cache read failed, continuing"),
        }
    }

    // 2. Registry pull — if a client is supplied.
    if let Some(client) = registry {
        tried.push(format!("registry {canonical}"));
        match try_rootfs_registry(client, layout, &oci_ref).await {
            Ok(art) => {
                debug!(ref_name = %canonical, "rootfs: registry pull succeeded");
                return Ok(art);
            }
            Err(err) => warn!(?err, "rootfs: registry pull failed, continuing"),
        }
    } else {
        tried.push(format!("registry {canonical} (skipped — no client)"));
    }

    // 3. Source build — not yet implemented. The sovereignty story is
    // that an air-gapped node should still be able to construct the
    // rootfs (debootstrap for Debian, pacstrap for Arch, apk-static for
    // Alpine, …). That's per-distro complexity that earned its own
    // follow-up.
    Err(RootfsResolveError::NotFound {
        tried: tried.join(", "),
    })
}

async fn try_rootfs_registry(
    client: &RegistryClient,
    layout: &ImageLayout,
    reference: &Reference,
) -> Result<RootfsArtifact, RootfsResolveError> {
    let auth = resolve_auth_for(Some(reference.registry()), &CredentialOverride::default());
    client.pull(reference, &auth, layout).await?;
    let mut art = read_rootfs_layers_from_cache(layout, &reference.whole())?;
    art.provenance = RootfsProvenance::Registry(reference.whole());
    Ok(art)
}

fn read_rootfs_layers_from_cache(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<RootfsArtifact, RootfsResolveError> {
    let entry =
        layout
            .lookup_ref(ref_name)?
            .ok_or_else(|| RootfsResolveError::MalformedArtifact {
                ref_name: ref_name.into(),
                detail: "ref vanished from layout during read".into(),
            })?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;

    if manifest.layers.is_empty() {
        return Err(RootfsResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: "no layers in manifest".into(),
        });
    }
    let layers: Vec<PathBuf> = manifest
        .layers
        .iter()
        .map(|l| layout.blob_path(&l.digest))
        .collect::<Result<Vec<_>, _>>()
        .map_err(RootfsResolveError::Registry)?;

    Ok(RootfsArtifact {
        layers,
        provenance: RootfsProvenance::Cache(ref_name.into()),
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
