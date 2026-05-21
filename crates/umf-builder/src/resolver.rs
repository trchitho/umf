//! Component resolution: `registry → local cache → source build`.
//!
//! Applies uniformly to every component directive (FROM, KERNEL consumer mode,
//! BOOTLOADER, ROOTFS, FIRMWARE, INITRD). Sovereignty-first: an air-gapped
//! node must be able to produce any artifact from source alone — registries
//! and caches are accelerators, never preconditions.
//!
//! This module exposes:
//!
//! * [`resolve_bootloader`] (issue #15) — picks a UEFI bootloader binary.
//! * [`resolve_rootfs`] (issue #48) — picks a distro rootfs tarball, with
//!   an Alpine upstream-fetch fallback in addition to the shared registry +
//!   cache chain.
//!
//! KERNEL consumer (#16) and INITRD will follow the same shape as they
//! land.

use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use oci_client::Reference;
use oci_client::secrets::RegistryAuth;
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, info, warn};
use umf_core::architecture::Architecture;
use umf_core::ast::BootloaderKind;
use umf_core::l0::{L0Kind, Payload};

use crate::introspect::introspect;
use crate::registry::error::RegistryError;
use crate::registry::{ImageLayout, RegistryClient};

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by the bootloader resolver.
#[derive(Debug, Error)]
pub enum BootloaderResolveError {
    /// Every fallback in the chain missed.
    #[error("no bootloader binary found (tried {tried})")]
    NotFound {
        /// Comma-separated list of locations that were probed, in order.
        tried: String,
    },

    /// The bootloader registry reference was malformed.
    #[error("malformed registry reference {ref_name:?}: {detail}")]
    MalformedRef {
        /// The offending input.
        ref_name: String,
        /// Underlying parse failure.
        detail: String,
    },

    /// A pulled artifact didn't carry the expected
    /// `org.imagilux.umf.type=bootloader` shape, or no `.efi` payload could
    /// be located inside its layers.
    #[error("bootloader artifact {ref_name:?} is malformed: {detail}")]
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

// ── Output ──────────────────────────────────────────────────────────────────

/// Resolved bootloader: the EFI binary bytes plus provenance.
#[derive(Debug, Clone)]
pub struct BootloaderArtifact {
    /// Raw PE/EFI binary, ready to write into the ESP.
    pub bytes: Vec<u8>,
    /// Where the resolver found it. Useful for logging and the build log.
    pub source: BootloaderSource,
}

/// Provenance of a resolved bootloader binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootloaderSource {
    /// The caller passed an explicit `bootloader_path` — this short-circuits
    /// every chain step.
    Override(PathBuf),
    /// Pulled from a remote registry into the cache and read from there.
    Registry(String),
    /// Already in the on-disk OCI image-layout cache; no network access.
    Cache(String),
    /// Found on the host's `/usr/lib/...` install paths.
    Host(PathBuf),
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Resolve a bootloader binary for `kind`, walking the standard chain:
///
/// 1. `override_path` — when supplied, returns immediately.
/// 2. `registry_ref` (only when `registry` is also supplied) — try to pull;
///    on success, return the binary.
/// 3. Cache — `registry_ref` is looked up directly in `layout`; if it's
///    already there (offline-cached, prior pull), use it without the network.
/// 4. Host install — well-known `/usr/lib/...` paths for the selected kind.
///
/// Source build (compile from upstream) is the sovereignty endpoint per the
/// spec but is intentionally out of scope for issue #15 — until the kernel
/// build environment lands (issue #22) the same machinery isn't usable for
/// bootloaders either.
pub async fn resolve_bootloader(
    kind: BootloaderKind,
    architecture: Architecture,
    registry: Option<&RegistryClient>,
    layout: &ImageLayout,
    override_path: Option<&Path>,
    registry_ref: Option<&str>,
) -> Result<BootloaderArtifact, BootloaderResolveError> {
    if let Some(path) = override_path {
        debug!(path = %path.display(), "bootloader: using explicit override");
        let bytes = fs::read(path)?;
        return Ok(BootloaderArtifact {
            bytes,
            source: BootloaderSource::Override(path.to_path_buf()),
        });
    }

    let mut tried: Vec<String> = Vec::new();

    if let Some(rref) = registry_ref {
        // Cache before registry: a hit means we never need the network.
        tried.push(format!("cache {rref}"));
        if layout.lookup_ref(rref)?.is_some() {
            match read_artifact_from_cache(layout, rref) {
                Ok(art) => {
                    debug!(rref, "bootloader: cache hit");
                    return Ok(art);
                }
                Err(err) => warn!(?err, "bootloader: cache read failed, continuing"),
            }
        }

        if let Some(client) = registry {
            tried.push(format!("registry {rref}"));
            match try_registry(client, layout, rref).await {
                Ok(art) => {
                    debug!(rref, "bootloader: registry pull succeeded");
                    return Ok(art);
                }
                Err(err) => warn!(?err, "bootloader: registry pull failed, continuing"),
            }
        }
    }

    for host in host_paths(kind, architecture) {
        tried.push(format!("host {}", host.display()));
        if host.is_file() {
            debug!(path = %host.display(), "bootloader: host fallback hit");
            let bytes = fs::read(&host)?;
            return Ok(BootloaderArtifact {
                bytes,
                source: BootloaderSource::Host(host),
            });
        }
    }

    Err(BootloaderResolveError::NotFound {
        tried: tried.join(", "),
    })
}

// ── Internal helpers ────────────────────────────────────────────────────────

async fn try_registry(
    client: &RegistryClient,
    layout: &ImageLayout,
    rref: &str,
) -> Result<BootloaderArtifact, BootloaderResolveError> {
    let reference: Reference =
        rref.parse().map_err(
            |e: oci_client::ParseError| BootloaderResolveError::MalformedRef {
                ref_name: rref.into(),
                detail: e.to_string(),
            },
        )?;
    client
        .pull(&reference, &RegistryAuth::Anonymous, layout)
        .await?;
    read_artifact_from_cache(layout, &reference.whole())
}

fn read_artifact_from_cache(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<BootloaderArtifact, BootloaderResolveError> {
    let profile = introspect(layout, ref_name)?;
    if profile.kind != L0Kind::Payload(Payload::Bootloader) {
        return Err(BootloaderResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: format!(
                "expected org.imagilux.umf.type=bootloader, got {:?}",
                profile.kind
            ),
        });
    }

    let entry =
        layout
            .lookup_ref(ref_name)?
            .ok_or_else(|| BootloaderResolveError::MalformedArtifact {
                ref_name: ref_name.into(),
                detail: "ref vanished from layout during read".into(),
            })?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;

    for layer in &manifest.layers {
        let layer_bytes = layout.read_blob(&layer.digest)?;
        if let Some(bytes) = find_efi_in_layer(&layer_bytes) {
            return Ok(BootloaderArtifact {
                bytes,
                source: BootloaderSource::Cache(ref_name.into()),
            });
        }
    }

    Err(BootloaderResolveError::MalformedArtifact {
        ref_name: ref_name.into(),
        detail: "no .efi binary found in any layer".into(),
    })
}

/// Walk a layer's tar contents (gzipped or plain) and return the bytes of
/// the first `*.efi` entry. UEFI cares about the binary itself, not its
/// path inside the artifact, so we don't require a specific layout — any
/// `.efi` in any layer is acceptable for v1.
fn find_efi_in_layer(layer_bytes: &[u8]) -> Option<Vec<u8>> {
    // Heuristic: try gunzip; if that fails, treat the layer as a bare tar.
    // OCI layer media types declare this explicitly, but the resolver is
    // permissive to accommodate either form.
    let decompressed = {
        let mut gz = GzDecoder::new(layer_bytes);
        let mut buf = Vec::new();
        if gz.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
            buf
        } else {
            layer_bytes.to_vec()
        }
    };

    let mut archive = tar::Archive::new(&decompressed[..]);
    let entries = archive.entries().ok()?;
    for entry in entries.flatten() {
        let path_lower = entry.path().ok()?.to_string_lossy().to_lowercase();
        if path_lower.ends_with(".efi") {
            let mut entry = entry;
            let mut buf = Vec::new();
            if entry.read_to_end(&mut buf).is_ok() && !buf.is_empty() {
                return Some(buf);
            }
        }
    }
    None
}

fn host_paths(kind: BootloaderKind, architecture: Architecture) -> Vec<PathBuf> {
    let efi_name = architecture.systemd_boot_filename();
    match kind {
        BootloaderKind::SystemdBoot => vec![
            // Debian, Ubuntu, Arch — installed by the `systemd` (or
            // `systemd-boot`) package.
            PathBuf::from(format!("/usr/lib/systemd/boot/efi/{efi_name}")),
            // Fedora, RHEL — split into the `systemd-boot-unsigned` package.
            PathBuf::from(format!("/usr/lib/systemd-boot/{efi_name}")),
            // Alternate path some distros use under /lib instead of /usr/lib.
            PathBuf::from(format!("/lib/systemd/boot/efi/{efi_name}")),
        ],
        // GRUB is not wired in this release — disk.rs rejects it earlier — but
        // the host-path table exists so future expansion lands here cleanly.
        BootloaderKind::Grub => Vec::new(),
        BootloaderKind::None => Vec::new(),
    }
}

// ── ROOTFS resolver (issue #48) ─────────────────────────────────────────────

/// Errors produced by the ROOTFS resolver.
#[derive(Debug, Error)]
pub enum RootfsResolveError {
    /// The chain ran to the end without finding a usable rootfs.
    #[error("no rootfs tarball found (tried {tried})")]
    NotFound {
        /// Comma-separated list of locations that were probed, in order.
        tried: String,
    },

    /// The `ROOTFS <distribution>:<release>` reference didn't parse.
    #[error("malformed ROOTFS reference {0:?}: expected `<distribution>:<release>`")]
    MalformedReference(String),

    /// The distribution is recognised but its release string isn't yet
    /// supported by the upstream-fetch fallback. For Alpine, v1 requires
    /// a full `X.Y.Z` patch version.
    #[error("ROOTFS {distro}:{release} — {detail}")]
    UnsupportedRelease {
        /// Distribution name (e.g. `"alpine"`).
        distro: String,
        /// Release string as supplied in the directive.
        release: String,
        /// Why the release wasn't accepted.
        detail: String,
    },

    /// The distribution name doesn't have an upstream-fetch implementation
    /// yet. Only Alpine is supported in v1; Debian / Ubuntu / etc. ship
    /// in follow-ups.
    #[error(
        "ROOTFS distribution {0:?} has no upstream-fetch fallback yet \
         (registry / cache / override paths still work)"
    )]
    UnsupportedDistro(String),

    /// The bootloader registry reference was malformed.
    #[error("malformed registry reference {ref_name:?}: {detail}")]
    MalformedRef {
        /// The offending input.
        ref_name: String,
        /// Underlying parse failure.
        detail: String,
    },

    /// A pulled artifact didn't carry the expected
    /// `org.imagilux.umf.type=rootfs` shape, or no tarball layer was found.
    #[error("rootfs artifact {ref_name:?} is malformed: {detail}")]
    MalformedArtifact {
        /// The artifact's ref name.
        ref_name: String,
        /// What went wrong.
        detail: String,
    },

    /// Upstream-fetch HTTP error.
    #[error("upstream fetch from {url}: {detail}")]
    Upstream {
        /// URL that was being fetched.
        url: String,
        /// Underlying transport error.
        detail: String,
    },

    /// SHA-256 mismatch between the announced and computed digests.
    #[error(
        "rootfs tarball SHA-256 mismatch: expected {expected}, got {found} \
         (URL: {url})"
    )]
    ChecksumMismatch {
        /// SHA-256 hex string from the publisher's checksum file.
        expected: String,
        /// SHA-256 hex string we computed over the downloaded bytes.
        found: String,
        /// URL of the tarball.
        url: String,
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

/// Resolved rootfs: the path to a (possibly gzipped) tar archive plus
/// provenance.
///
/// The artifact holds onto any temp-storage backing the tarball (for the
/// upstream-fetch path) so the file stays alive while the caller unpacks
/// it. Dropping the artifact deletes that storage; cache-hit and override
/// paths point at long-lived files and are unaffected.
#[derive(Debug)]
pub struct RootfsArtifact {
    /// Filesystem path to the rootfs tarball (gzipped or plain).
    pub tarball_path: PathBuf,
    /// Where the resolver found the tarball. Useful for logging and the
    /// build log.
    pub provenance: RootfsProvenance,
    // Kept private so callers can't accidentally split the path from its
    // backing storage. `Some` when the path lives in a tempdir owned by
    // this artifact; `None` for cache / override paths.
    _scratch: Option<TempDir>,
}

/// Provenance of a resolved rootfs tarball.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RootfsProvenance {
    /// The caller passed an explicit `--rootfs-tarball` path.
    Override(PathBuf),
    /// Pulled fresh from a remote registry into the layout cache.
    Registry(String),
    /// Already cached in the on-disk OCI image-layout — no network access.
    Cache(String),
    /// Fetched from the distro's upstream HTTP mirror.
    Upstream {
        /// URL the tarball was downloaded from.
        url: String,
        /// Distribution slug (e.g. `"alpine"`).
        distro: String,
        /// Release identifier (e.g. `"3.21.0"`).
        release: String,
    },
}

/// Resolve a `ROOTFS <distribution>:<release>` reference, walking the
/// standard chain:
///
/// 1. `override_path` — when supplied, returns immediately.
/// 2. Cache — `registry_ref` looked up directly in `layout`.
/// 3. Registry — only when a `registry` client is also supplied.
/// 4. Upstream HTTP fetch — currently implemented for Alpine only; other
///    distros return [`RootfsResolveError::UnsupportedDistro`].
pub async fn resolve_rootfs(
    reference: &str,
    architecture: Architecture,
    registry: Option<&RegistryClient>,
    layout: &ImageLayout,
    override_path: Option<&Path>,
    registry_ref: Option<&str>,
) -> Result<RootfsArtifact, RootfsResolveError> {
    if let Some(path) = override_path {
        debug!(path = %path.display(), "rootfs: using explicit override");
        // Sanity: the path must exist; we want a clear error rather than a
        // confusing tar-unpack failure later.
        if !path.is_file() {
            return Err(RootfsResolveError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("rootfs override path {} not found", path.display()),
            )));
        }
        return Ok(RootfsArtifact {
            tarball_path: path.to_path_buf(),
            provenance: RootfsProvenance::Override(path.to_path_buf()),
            _scratch: None,
        });
    }

    let mut tried: Vec<String> = Vec::new();

    if let Some(rref) = registry_ref {
        tried.push(format!("cache {rref}"));
        if layout.lookup_ref(rref)?.is_some() {
            match read_rootfs_from_cache(layout, rref) {
                Ok(art) => {
                    debug!(rref, "rootfs: cache hit");
                    return Ok(art);
                }
                Err(err) => warn!(?err, "rootfs: cache read failed, continuing"),
            }
        }

        if let Some(client) = registry {
            tried.push(format!("registry {rref}"));
            match try_rootfs_registry(client, layout, rref).await {
                Ok(art) => {
                    debug!(rref, "rootfs: registry pull succeeded");
                    return Ok(art);
                }
                Err(err) => warn!(?err, "rootfs: registry pull failed, continuing"),
            }
        }
    }

    let (distro, release) = parse_rootfs_reference(reference)?;
    match distro.as_str() {
        "alpine" => {
            tried.push(format!("upstream alpine {release}"));
            match fetch_alpine_minirootfs(&release, architecture).await {
                Ok(art) => Ok(art),
                Err(err) => {
                    warn!(?err, "rootfs: upstream alpine fetch failed");
                    Err(RootfsResolveError::NotFound {
                        tried: tried.join(", "),
                    })
                }
            }
        }
        _ => Err(RootfsResolveError::UnsupportedDistro(distro)),
    }
}

fn parse_rootfs_reference(reference: &str) -> Result<(String, String), RootfsResolveError> {
    let (distro, release) = reference
        .split_once(':')
        .ok_or_else(|| RootfsResolveError::MalformedReference(reference.into()))?;
    if distro.is_empty() || release.is_empty() {
        return Err(RootfsResolveError::MalformedReference(reference.into()));
    }
    Ok((distro.to_string(), release.to_string()))
}

async fn try_rootfs_registry(
    client: &RegistryClient,
    layout: &ImageLayout,
    rref: &str,
) -> Result<RootfsArtifact, RootfsResolveError> {
    let reference: Reference =
        rref.parse().map_err(
            |e: oci_client::ParseError| RootfsResolveError::MalformedRef {
                ref_name: rref.into(),
                detail: e.to_string(),
            },
        )?;
    client
        .pull(&reference, &RegistryAuth::Anonymous, layout)
        .await?;
    let mut art = read_rootfs_from_cache(layout, &reference.whole())?;
    art.provenance = RootfsProvenance::Registry(reference.whole());
    Ok(art)
}

fn read_rootfs_from_cache(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<RootfsArtifact, RootfsResolveError> {
    let profile = introspect(layout, ref_name)?;
    if profile.kind != L0Kind::Payload(Payload::Rootfs) {
        return Err(RootfsResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: format!(
                "expected org.imagilux.umf.type=rootfs, got {:?}",
                profile.kind
            ),
        });
    }

    let entry =
        layout
            .lookup_ref(ref_name)?
            .ok_or_else(|| RootfsResolveError::MalformedArtifact {
                ref_name: ref_name.into(),
                detail: "ref vanished from layout during read".into(),
            })?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;

    // For a rootfs payload artifact we expect a single layer (the tarball);
    // be lenient and grab the first one when there are multiple.
    let layer = manifest
        .layers
        .first()
        .ok_or_else(|| RootfsResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: "no layers in manifest".into(),
        })?;
    let tarball_path = layout
        .blob_path(&layer.digest)
        .map_err(RootfsResolveError::Registry)?;

    Ok(RootfsArtifact {
        tarball_path,
        provenance: RootfsProvenance::Cache(ref_name.into()),
        _scratch: None,
    })
}

/// Base URL of the Alpine package CDN (without trailing slash). Defining
/// it as a constant means future mirror support is a one-line override
/// + an env-var hook, not a search-and-replace across the codebase.
const ALPINE_CDN_BASE_URL: &str = "https://dl-cdn.alpinelinux.org/alpine";

/// Fetch the Alpine minirootfs tarball for `release` (e.g. `"3.21.0"`)
/// from the official CDN, for the requested CPU architecture.
///
/// The release must be a full `X.Y.Z` triple because the CDN URL embeds
/// it verbatim — we don't query the directory listing yet, so shorthand
/// like `"3.21"` returns [`RootfsResolveError::UnsupportedRelease`].
async fn fetch_alpine_minirootfs(
    release: &str,
    architecture: Architecture,
) -> Result<RootfsArtifact, RootfsResolveError> {
    let parts: Vec<&str> = release.split('.').collect();
    if parts.len() != 3 {
        return Err(RootfsResolveError::UnsupportedRelease {
            distro: "alpine".into(),
            release: release.into(),
            detail: "first cut requires the full X.Y.Z patch version \
                     (e.g. `alpine:3.21.0`); shorthand like `alpine:3.21` \
                     not yet supported"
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

    use sha2::{Digest as _, Sha256};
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
            distro: "alpine".into(),
            release: release.into(),
        },
        _scratch: Some(scratch),
    })
}

/// User-Agent string sent on every HTTPS request the resolver makes.
/// Version pulled from `CARGO_PKG_VERSION` at build time so it tracks the
/// crate's release without manual edits.
const UMF_USER_AGENT: &str = concat!(
    "umf-builder/",
    env!("CARGO_PKG_VERSION"),
    " (sovereign-build)"
);

fn build_http_client() -> Result<reqwest::Client, RootfsResolveError> {
    reqwest::Client::builder()
        .user_agent(UMF_USER_AGENT)
        .build()
        .map_err(|e| RootfsResolveError::Upstream {
            url: "<client-build>".into(),
            detail: e.to_string(),
        })
}

// ── KERNEL resolver (issue #16) ─────────────────────────────────────────────

/// Errors produced by the KERNEL consumer-mode resolver.
#[derive(Debug, Error)]
pub enum KernelResolveError {
    /// The chain ran to the end without finding a usable kernel artifact.
    #[error("no kernel artifact found (tried {tried})")]
    NotFound {
        /// Comma-separated list of locations that were probed, in order.
        tried: String,
    },

    /// The `KERNEL <source>:<release>` reference didn't parse.
    #[error("malformed KERNEL reference {0:?}: expected `<source>:<release>`")]
    MalformedReference(String),

    /// The source name isn't recognised — v1 supports `linux` only.
    #[error(
        "KERNEL source {0:?} not supported yet (v1 only accepts `linux` — \
         upstream kernel.org tags)"
    )]
    UnsupportedSource(String),

    /// The registry reference was malformed.
    #[error("malformed registry reference {ref_name:?}: {detail}")]
    MalformedRef {
        /// The offending input.
        ref_name: String,
        /// Underlying parse failure.
        detail: String,
    },

    /// A pulled artifact didn't carry the expected
    /// `org.imagilux.umf.type=kernel` shape, or no kernel payload was found.
    #[error("kernel artifact {ref_name:?} is malformed: {detail}")]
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

/// Resolved kernel artifact: a tarball path containing `boot/vmlinuz-*` and
/// `lib/modules/<release>/` trees, plus provenance.
///
/// Holds onto any tempdir backing the tarball — dropping the artifact
/// removes that storage.
#[derive(Debug)]
pub struct KernelArtifact {
    /// Filesystem path to the kernel tarball (gzipped or plain). Layout
    /// inside is `boot/vmlinuz-<release>` + `lib/modules/<release>/...`.
    pub tarball_path: PathBuf,
    /// Release identifier extracted from the directive (e.g.
    /// `"6.6.79"` for `KERNEL linux:6.6.79`, with any leading `v` stripped).
    pub release: String,
    /// Where the resolver found the tarball.
    pub provenance: KernelProvenance,
    // Kept crate-private so external callers can't accidentally split the
    // path from its backing storage. `Some` when the path lives in a
    // tempdir owned by this artifact; `None` for cache / override paths.
    pub(crate) _scratch: Option<TempDir>,
}

/// Provenance of a resolved kernel artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelProvenance {
    /// The caller passed an explicit `--kernel-path`.
    Override(PathBuf),
    /// Pulled fresh from a remote registry into the layout cache.
    Registry(String),
    /// Already cached in the on-disk OCI image-layout.
    Cache(String),
}

/// Resolve a `KERNEL <source>:<release>` reference, walking the standard
/// chain:
///
/// 1. `override_path` — when supplied, returns immediately.
/// 2. Cache — `registry_ref` looked up directly in `layout`.
/// 3. Registry — only when a `registry` client is also supplied.
///
/// Upstream-fetch is deliberately not implemented for kernels in this
/// release. Per-distro pre-built kernel packaging (Alpine apk, Debian deb,
/// …) and upstream source build (kernel.org tarball + `KERNEL` producer
/// mode) are each their own substantial follow-up.
pub async fn resolve_kernel(
    reference: &str,
    registry: Option<&RegistryClient>,
    layout: &ImageLayout,
    override_path: Option<&Path>,
    registry_ref: Option<&str>,
) -> Result<KernelArtifact, KernelResolveError> {
    let (source, release) = parse_kernel_reference(reference)?;
    if source != "linux" {
        return Err(KernelResolveError::UnsupportedSource(source));
    }

    if let Some(path) = override_path {
        debug!(path = %path.display(), "kernel: using explicit override");
        if !path.is_file() {
            return Err(KernelResolveError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("kernel override path {} not found", path.display()),
            )));
        }
        return Ok(KernelArtifact {
            tarball_path: path.to_path_buf(),
            release,
            provenance: KernelProvenance::Override(path.to_path_buf()),
            _scratch: None,
        });
    }

    let mut tried: Vec<String> = Vec::new();

    if let Some(rref) = registry_ref {
        tried.push(format!("cache {rref}"));
        if layout.lookup_ref(rref)?.is_some() {
            match read_kernel_from_cache(layout, rref, &release) {
                Ok(art) => {
                    debug!(rref, "kernel: cache hit");
                    return Ok(art);
                }
                Err(err) => warn!(?err, "kernel: cache read failed, continuing"),
            }
        }

        if let Some(client) = registry {
            tried.push(format!("registry {rref}"));
            match try_kernel_registry(client, layout, rref, &release).await {
                Ok(art) => {
                    debug!(rref, "kernel: registry pull succeeded");
                    return Ok(art);
                }
                Err(err) => warn!(?err, "kernel: registry pull failed, continuing"),
            }
        }
    }

    Err(KernelResolveError::NotFound {
        tried: if tried.is_empty() {
            "(no --kernel-path, no --kernel-ref; upstream-fetch deferred to follow-up)".into()
        } else {
            tried.join(", ")
        },
    })
}

/// Split a `KERNEL <source>:<release>` reference into its two parts.
///
/// The release has any leading `v` stripped — `linux:v6.6.79` and
/// `linux:6.6.79` produce the same `("linux", "6.6.79")` pair. The spec
/// maps releases 1:1 to `torvalds/linux` git tags, which carry the `v`;
/// the in-tarball `lib/modules/<release>/` directory name omits it; we
/// normalise to the directory form so extraction matches without further
/// fiddling.
fn parse_kernel_reference(reference: &str) -> Result<(String, String), KernelResolveError> {
    let (source, release) = reference
        .split_once(':')
        .ok_or_else(|| KernelResolveError::MalformedReference(reference.into()))?;
    if source.is_empty() || release.is_empty() {
        return Err(KernelResolveError::MalformedReference(reference.into()));
    }
    let release = release.strip_prefix('v').unwrap_or(release).to_string();
    Ok((source.to_string(), release))
}

async fn try_kernel_registry(
    client: &RegistryClient,
    layout: &ImageLayout,
    rref: &str,
    release: &str,
) -> Result<KernelArtifact, KernelResolveError> {
    let reference: Reference =
        rref.parse().map_err(
            |e: oci_client::ParseError| KernelResolveError::MalformedRef {
                ref_name: rref.into(),
                detail: e.to_string(),
            },
        )?;
    client
        .pull(&reference, &RegistryAuth::Anonymous, layout)
        .await?;
    let mut art = read_kernel_from_cache(layout, &reference.whole(), release)?;
    art.provenance = KernelProvenance::Registry(reference.whole());
    Ok(art)
}

fn read_kernel_from_cache(
    layout: &ImageLayout,
    ref_name: &str,
    release: &str,
) -> Result<KernelArtifact, KernelResolveError> {
    let profile = introspect(layout, ref_name)?;
    if profile.kind != L0Kind::Payload(Payload::Kernel) {
        return Err(KernelResolveError::MalformedArtifact {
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
            .ok_or_else(|| KernelResolveError::MalformedArtifact {
                ref_name: ref_name.into(),
                detail: "ref vanished from layout during read".into(),
            })?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;
    let layer = manifest
        .layers
        .first()
        .ok_or_else(|| KernelResolveError::MalformedArtifact {
            ref_name: ref_name.into(),
            detail: "no layers in manifest".into(),
        })?;
    let tarball_path = layout
        .blob_path(&layer.digest)
        .map_err(KernelResolveError::Registry)?;

    Ok(KernelArtifact {
        tarball_path,
        release: release.to_string(),
        provenance: KernelProvenance::Cache(ref_name.into()),
        _scratch: None,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn override_short_circuits_chain() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let efi_path = dir.path().join("custom.efi");
        fs::write(&efi_path, b"MZ\x90\x00fake-pe").expect("seed efi");

        let art = resolve_bootloader(
            BootloaderKind::SystemdBoot,
            Architecture::host(),
            None,
            &layout,
            Some(&efi_path),
            None,
        )
        .await
        .expect("resolve");

        assert_eq!(art.bytes, b"MZ\x90\x00fake-pe");
        match art.source {
            BootloaderSource::Override(p) => assert_eq!(p, efi_path),
            other => panic!("expected Override, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn missing_everywhere_reports_what_was_tried() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        // BootloaderKind::None → no host paths, no override, no registry: errors.
        // Use SystemdBoot kind but with a registry ref that won't be found,
        // and rely on host paths missing in the test env (or on CI's host
        // paths being missing — which they usually are not, but the error
        // structure is what we verify).
        // To keep the test deterministic regardless of host install, pass
        // `None` for kind via the `None` variant which yields no host paths.
        let result = resolve_bootloader(
            BootloaderKind::None,
            Architecture::host(),
            None,
            &layout,
            None,
            Some("ghcr.io/imagilux/systemd-boot:latest"),
        )
        .await;

        match result {
            Err(BootloaderResolveError::NotFound { tried }) => {
                assert!(
                    tried.contains("ghcr.io/imagilux/systemd-boot:latest"),
                    "tried list should include the registry ref, got {tried:?}",
                );
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    #[test]
    fn find_efi_in_layer_picks_first_efi_entry() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;

        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);
            let payload = b"MZ\x90\x00fake-pe";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "boot/systemd-bootx64.efi", &payload[..])
                .expect("append");
            builder.finish().expect("finish");
        }
        let mut gz = Vec::new();
        {
            let mut enc = GzEncoder::new(&mut gz, Compression::fast());
            enc.write_all(&tar_bytes).expect("gz write");
            enc.finish().expect("gz finish");
        }

        let found = find_efi_in_layer(&gz).expect("find efi");
        assert_eq!(found, b"MZ\x90\x00fake-pe");
    }

    #[test]
    fn find_efi_in_layer_returns_none_when_absent() {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);
            let payload = b"hello";
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "README", &payload[..])
                .expect("append");
            builder.finish().expect("finish");
        }
        assert!(find_efi_in_layer(&tar_bytes).is_none());
    }

    // ── ROOTFS resolver tests ───────────────────────────────────────────────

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

        assert_eq!(art.tarball_path, tarball);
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

    #[test]
    fn rootfs_parse_reference_splits_distro_release() {
        assert_eq!(
            parse_rootfs_reference("alpine:3.21.0").expect("parse"),
            ("alpine".to_string(), "3.21.0".to_string()),
        );
        assert_eq!(
            parse_rootfs_reference("debian:bookworm").expect("parse"),
            ("debian".to_string(), "bookworm".to_string()),
        );
    }

    #[test]
    fn rootfs_parse_reference_rejects_malformed() {
        let cases = ["", "alpine", "alpine:", ":3.21.0", ":"];
        for c in cases {
            match parse_rootfs_reference(c) {
                Err(RootfsResolveError::MalformedReference(s)) => {
                    assert_eq!(s, c);
                }
                other => panic!("expected MalformedReference for {c:?}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn rootfs_unsupported_distro_errors_without_network() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        let err = resolve_rootfs(
            "debian:bookworm",
            Architecture::host(),
            None,
            &layout,
            None,
            None,
        )
        .await
        .unwrap_err();
        match err {
            RootfsResolveError::UnsupportedDistro(d) => assert_eq!(d, "debian"),
            other => panic!("expected UnsupportedDistro, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rootfs_alpine_shorthand_release_errors_without_network() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        // `alpine:3.21` is 2-parts; first cut needs `alpine:3.21.0`. The
        // resolver short-circuits before touching the network — so this
        // test runs in any environment.
        let err = resolve_rootfs(
            "alpine:3.21",
            Architecture::host(),
            None,
            &layout,
            None,
            None,
        )
        .await
        .unwrap_err();
        // Wrapped in NotFound after the upstream fetch fallthrough warning.
        match err {
            RootfsResolveError::NotFound { tried } => {
                assert!(
                    tried.contains("upstream alpine 3.21"),
                    "got tried={tried:?}"
                );
            }
            RootfsResolveError::UnsupportedRelease { release, .. } => {
                // Either route is fine; both signal the same root cause.
                assert_eq!(release, "3.21");
            }
            other => panic!("expected NotFound or UnsupportedRelease, got {other:?}"),
        }
    }

    // ── KERNEL resolver tests ──────────────────────────────────────────────

    #[tokio::test]
    async fn kernel_override_short_circuits_chain() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let tarball = dir.path().join("custom-kernel.tar");
        fs::write(&tarball, b"fake-kernel-tarball").expect("seed");

        let art = resolve_kernel("linux:6.6.79", None, &layout, Some(&tarball), None)
            .await
            .expect("resolve");

        assert_eq!(art.tarball_path, tarball);
        assert_eq!(art.release, "6.6.79");
        assert_eq!(art.provenance, KernelProvenance::Override(tarball));
    }

    #[tokio::test]
    async fn kernel_release_v_prefix_normalised() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let tarball = dir.path().join("custom-kernel.tar");
        fs::write(&tarball, b"x").expect("seed");

        // `KERNEL linux:v6.6.79` should normalise to release "6.6.79" so the
        // module-tree lookup at `<staging>/lib/modules/6.6.79/` works.
        let art = resolve_kernel("linux:v6.6.79", None, &layout, Some(&tarball), None)
            .await
            .expect("resolve");
        assert_eq!(art.release, "6.6.79");
    }

    #[tokio::test]
    async fn kernel_override_missing_file_errors() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let missing = dir.path().join("nope.tar");
        let err = resolve_kernel("linux:6.6.79", None, &layout, Some(&missing), None)
            .await
            .unwrap_err();
        match err {
            KernelResolveError::Io(io_err) => {
                assert_eq!(io_err.kind(), std::io::ErrorKind::NotFound);
            }
            other => panic!("expected Io NotFound, got {other:?}"),
        }
    }

    #[test]
    fn kernel_parse_reference_splits_source_release() {
        assert_eq!(
            parse_kernel_reference("linux:6.6.79").expect("parse"),
            ("linux".to_string(), "6.6.79".to_string()),
        );
        assert_eq!(
            parse_kernel_reference("linux:v6.6.79").expect("parse"),
            ("linux".to_string(), "6.6.79".to_string()),
        );
    }

    #[test]
    fn kernel_parse_reference_rejects_malformed() {
        let cases = ["", "linux", "linux:", ":6.6.79", ":"];
        for c in cases {
            match parse_kernel_reference(c) {
                Err(KernelResolveError::MalformedReference(s)) => assert_eq!(s, c),
                other => panic!("expected MalformedReference for {c:?}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn kernel_unsupported_source_errors() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = resolve_kernel("freebsd:14.0", None, &layout, None, None)
            .await
            .unwrap_err();
        match err {
            KernelResolveError::UnsupportedSource(s) => assert_eq!(s, "freebsd"),
            other => panic!("expected UnsupportedSource, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn kernel_chain_exhausted_when_no_inputs() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = resolve_kernel("linux:6.6.79", None, &layout, None, None)
            .await
            .unwrap_err();
        match err {
            KernelResolveError::NotFound { tried } => {
                assert!(
                    tried.contains("upstream-fetch deferred"),
                    "tried message should explain why: {tried}",
                );
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    }

    /// Ignored — pulls a real ~5 MiB tarball from
    /// `dl-cdn.alpinelinux.org`. Activate with `cargo test --workspace --
    /// --ignored rootfs_alpine_real_fetch`.
    #[tokio::test]
    #[ignore = "fetches a real Alpine minirootfs from the network"]
    async fn rootfs_alpine_real_fetch_and_sha_verification() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        let art = resolve_rootfs(
            "alpine:3.21.0",
            Architecture::host(),
            None,
            &layout,
            None,
            None,
        )
        .await
        .expect("resolve real alpine");

        match &art.provenance {
            RootfsProvenance::Upstream {
                distro, release, ..
            } => {
                assert_eq!(distro, "alpine");
                assert_eq!(release, "3.21.0");
            }
            other => panic!("expected Upstream, got {other:?}"),
        }
        let meta = std::fs::metadata(&art.tarball_path).expect("tarball metadata");
        assert!(
            meta.len() > 1_000_000,
            "tarball suspiciously small: {} bytes",
            meta.len(),
        );

        // Smoke-test unpack into staging — confirms the archive is well-formed
        // and gzip-detected correctly.
        let mut staging = crate::staging::BuildStaging::new().expect("staging");
        staging
            .unpack_tarball(&art.tarball_path)
            .expect("unpack alpine minirootfs");
        // Alpine minirootfs always carries /etc/os-release.
        let os_release = staging.path().join("etc/os-release");
        assert!(
            os_release.is_file(),
            "missing /etc/os-release in unpacked staging"
        );
        let content = std::fs::read_to_string(&os_release).expect("read os-release");
        assert!(
            content.contains("Alpine"),
            "/etc/os-release missing Alpine marker: {content}",
        );
    }
}
