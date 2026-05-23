//! Component resolution: `registry → local cache → source build`.
//!
//! Applies uniformly to every OCI reference (FROM, BOOTLOADER, ROOTFS).
//! Sovereignty-first: an air-gapped node must be able to produce any artifact
//! from source alone — registries and caches are accelerators, never
//! preconditions.
//!
//! This module exposes:
//!
//! * [`resolve_bootloader`] — picks a UEFI bootloader binary.
//! * [`resolve_rootfs`] — picks a rootfs OCI image. The ref shape is the
//!   same one `FROM` consumes in a container Dockerfile
//!   (`alpine:3.21.0`, `debian:bookworm`, `myorg/curated-rootfs:1.0`);
//!   resolution flows through the standard OCI distribution pipeline,
//!   not any per-distro special case.
//! * [`resolve_from_kernel`] — picks the kernel artifact a VM build's
//!   `FROM` references. Same OCI pull pipeline as rootfs, plus an
//!   `org.imagilux.umf.type=kernel` label check on the resolved artifact.
//!
//! Initramfs assembly happens in [`crate::initrd`], not here — it operates
//! on the staged kernel binaries rather than on a network-resolved artifact.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use oci_client::Reference;
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, warn};
use umf_core::architecture::Architecture;
use umf_core::ast::BootloaderKind;
use umf_core::l0::{L0Kind, Payload};
use umf_oci::registry::auth::{CredentialOverride, resolve_auth_for};

use crate::introspect::introspect;
use umf_oci::registry::error::RegistryError;
use umf_oci::registry::{ImageLayout, RegistryClient};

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
    let auth = resolve_auth_for(Some(reference.registry()), &CredentialOverride::default());
    client.pull(&reference, &auth, layout).await?;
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

// ── ROOTFS resolver ─────────────────────────────────────────────────────────
//
// `ROOTFS <ref>` resolves to an OCI image — the same kind of artifact a
// `FROM <ref>` line in a container Dockerfile pulls. The distros' own
// official images on Docker Hub *are* the rootfs sources; there is no
// per-distro CDN special-case. The resolver uses the standard OCI
// distribution pipeline (oci-client + the on-disk image-layout cache) for
// every distro equally — `alpine:3.21.0`, `debian:bookworm`,
// `myorg/curated-rootfs:1.0` all flow through the same code path.

/// Errors produced by the ROOTFS resolver.
#[derive(Debug, Error)]
pub enum RootfsResolveError {
    /// The chain ran to the end without resolving the rootfs.
    #[error("rootfs not found (tried {tried})")]
    NotFound {
        /// Comma-separated list of locations that were probed, in order.
        tried: String,
    },

    /// The reference didn't parse as a valid OCI reference (the same
    /// shape Docker / containerd expect: `[registry/]name[:tag|@digest]`).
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
/// Multi-layer images are unpacked in manifest order — same model as
/// Docker. The single-layer case (most public distro images on Docker
/// Hub) is the common path; multi-layer custom images work too, though
/// Docker `.wh.foo` whiteouts aren't currently honoured by the staging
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

// ── FROM kernel resolver ────────────────────────────────────────────────────
//
// In VM builds (FIRMWARE present), `FROM <ref>` references the kernel
// artifact. Resolution mirrors `resolve_rootfs` — same OCI pull pipeline,
// same on-disk layout cache. The difference is a label introspection step
// that rejects anything not marked `org.imagilux.umf.type=kernel`.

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

    // ── FROM kernel resolver tests ─────────────────────────────────────────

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

    // (`rootfs_*_real_fetch` integration tests for the public Docker
    // Hub OCI pull live in `crates/umf-builder/tests/` rather than
    // here; this `mod tests` is for offline-deterministic unit tests
    // that don't require network or credentials.)
}
