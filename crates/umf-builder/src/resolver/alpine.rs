//! Alpine-specific upstream-fetch implementation for the ROOTFS resolver.
//!
//! Alpine is **one of several possible distros** UMF can pull minirootfs
//! tarballs from upstream. It happens to be the only one currently
//! implemented because its publishing model is the simplest:
//!
//! * Static CDN URL pattern with the release embedded.
//! * Per-release SHA-256 sidecar file for integrity.
//! * Small (~5 MiB) tarballs that can be downloaded synchronously
//!   without progress reporting.
//!
//! Future distros (Debian, Ubuntu, Fedora, Arch, …) each get their own
//! sibling module under `crate::resolver` — they will need
//! debootstrap-style construction or per-package extraction, and *that*
//! complexity is what's keeping them out of the first cut, not any
//! preference for Alpine.
//!
//! The public surface of this module is one function:
//!
//! * [`fetch_minirootfs`] — `release: &str + architecture: Architecture
//!   → RootfsArtifact`.
//!
//! Everything else (URL composition, SHA-256 verification, tempfile
//! streaming) is private and Alpine-specific.

use std::io::Write as _;

use sha2::{Digest as _, Sha256};
use tracing::info;
use umf_core::architecture::Architecture;

use super::{RootfsArtifact, RootfsProvenance, RootfsResolveError, build_http_client};

/// Distro slug used in [`RootfsResolveError::UnsupportedRelease`] and
/// the `Upstream` provenance — also the `<distro>` token UMF sources
/// write in `ROOTFS alpine:<release>`.
pub const DISTRO_SLUG: &str = "alpine";

/// Base URL of the Alpine package CDN (without trailing slash). Set as
/// a constant so a future mirror override is a one-line change or an
/// env-var hook, not a search-and-replace across the codebase.
const ALPINE_CDN_BASE_URL: &str = "https://dl-cdn.alpinelinux.org/alpine";

/// Fetch the Alpine minirootfs tarball for `release` (e.g. `"3.21.0"`)
/// from the official CDN, for the requested CPU architecture. Verifies
/// the published SHA-256 sidecar before returning.
///
/// `release` must be a full `X.Y.Z` triple — the CDN URL embeds it
/// verbatim and we don't query the directory listing yet, so shorthand
/// like `"3.21"` returns
/// [`RootfsResolveError::UnsupportedRelease`].
pub async fn fetch_minirootfs(
    release: &str,
    architecture: Architecture,
) -> Result<RootfsArtifact, RootfsResolveError> {
    let parts: Vec<&str> = release.split('.').collect();
    if parts.len() != 3 {
        return Err(RootfsResolveError::UnsupportedRelease {
            distro: DISTRO_SLUG.into(),
            release: release.into(),
            detail: "Alpine's CDN URL pattern embeds the full X.Y.Z patch \
                     version (e.g. `alpine:3.21.0`); shorthand without a \
                     patch component is not supported"
                .into(),
        });
    }
    let arch = architecture.linux_arch_string();
    let major_minor = format!("{}.{}", parts[0], parts[1]);
    let url = format!(
        "{ALPINE_CDN_BASE_URL}/v{major_minor}/releases/{arch}/\
         alpine-minirootfs-{release}-{arch}.tar.gz",
    );
    let sha_url = format!("{url}.sha256");

    info!(url = %url, "rootfs: fetching alpine minirootfs");

    let client = build_http_client()?;

    // Fetch the SHA256 sidecar first so we know what to verify against.
    let expected_sha = client
        .get(&sha_url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| RootfsResolveError::Upstream {
            url: sha_url.clone(),
            detail: e.to_string(),
        })?
        .text()
        .await
        .map_err(|e| RootfsResolveError::Upstream {
            url: sha_url.clone(),
            detail: e.to_string(),
        })?;
    let expected_sha = expected_sha
        .split_whitespace()
        .next()
        .ok_or_else(|| RootfsResolveError::Upstream {
            url: sha_url.clone(),
            detail: "empty sha256 file".into(),
        })?
        .to_lowercase();

    // Stream the tarball to a tempfile so we don't hold ~5–50 MiB in memory.
    let scratch = tempfile::Builder::new()
        .prefix("umf-rootfs-")
        .tempdir()
        .map_err(RootfsResolveError::Io)?;
    let tarball_path = scratch
        .path()
        .join(format!("alpine-minirootfs-{release}-{arch}.tar.gz"));

    let mut response = client
        .get(&url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| RootfsResolveError::Upstream {
            url: url.clone(),
            detail: e.to_string(),
        })?;

    let mut hasher = Sha256::new();
    let mut file = std::fs::File::create(&tarball_path).map_err(RootfsResolveError::Io)?;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| RootfsResolveError::Upstream {
            url: url.clone(),
            detail: e.to_string(),
        })?
    {
        hasher.update(&chunk);
        file.write_all(&chunk).map_err(RootfsResolveError::Io)?;
    }
    file.flush().map_err(RootfsResolveError::Io)?;
    drop(file);

    let computed = hex::encode(hasher.finalize());
    if computed != expected_sha {
        return Err(RootfsResolveError::ChecksumMismatch {
            expected: expected_sha,
            found: computed,
            url,
        });
    }

    Ok(RootfsArtifact {
        tarball_path,
        provenance: RootfsProvenance::Upstream {
            url,
            distro: DISTRO_SLUG.into(),
            release: release.into(),
        },
        _scratch: Some(scratch),
    })
}
