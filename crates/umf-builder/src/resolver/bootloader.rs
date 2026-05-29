//! Bootloader resolution: `override → cache → registry → host install`.
//!
//! Picks a UEFI bootloader binary for a VM build's `BOOTLOADER` directive,
//! walking the standard `registry → local cache → source build` chain
//! (with an explicit-override short-circuit and a host-install fallback).

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use oci_client::Reference;
use tracing::{debug, warn};
use umf_core::architecture::Architecture;
use umf_core::ast::BootloaderKind;
use umf_core::l0::{L0Kind, Payload};
use umf_oci::registry::auth::{CredentialOverride, resolve_auth_for};

use crate::introspect::introspect;
use thiserror::Error;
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
/// 2. Cache — `registry_ref` is looked up directly in `layout`; if it's
///    already there (offline-cached, prior pull), use it without the network.
/// 3. `registry_ref` (only when a `registry` client is also supplied) — try
///    to pull; on success, return the binary.
/// 4. Host install — well-known `/usr/lib/...` paths for the selected kind.
///
/// Cache is probed before the registry, so an offline rebuild reuses a
/// previously-pulled bootloader. Unlike [`super::resolve_rootfs`] /
/// [`super::resolve_from_kernel`], the bootloader has no intrinsic OCI ref
/// (its directive value is `kind`, an enum, not a reference string):
/// `registry_ref` is the *only* ref this resolver has, so when it's `None`
/// both the cache and registry rungs are skipped and resolution goes straight
/// to the host-install fallback.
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
}
