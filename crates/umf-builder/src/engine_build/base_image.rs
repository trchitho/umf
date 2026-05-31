//! FROM-image pull + base-image resolution.
//!
//! Pulls the FROM reference into the layout (skipping the network
//! round-trip when it's already cached), then reads the base image's
//! manifest + image-config to seed the in-progress [`ImageConfig`] and
//! the base layer chain.

use std::collections::BTreeMap;

use bytes::Bytes;
use oci_client::manifest::OciImageManifest;
use tracing::debug;
use umf_core::architecture::Architecture;
use umf_core::l0::L0Kind;
use umf_oci::image::{ContainerConfig, ImageConfig, LayerSource};
use umf_oci::registry::error::RegistryError;
use umf_oci::registry::{
    CredentialOverride, ImageLayout, Reference, RegistryClient, resolve_auth_for,
};

use super::EngineBuildError;
use super::state::BaseImage;

/// Pull `ref_name` into `layout` and return the canonical (registry-qualified,
/// repository-canonicalized) form under which the pull was recorded —
/// callers should use *that* form when looking the ref up in the layout
/// (which is what the registry client stored).
///
/// Skips the network round-trip if the layout already contains the ref —
/// callers building the same recipe twice (or building a recipe whose
/// FROM is also in their local layout from a separate build) don't pay
/// the registry round-trip on every invocation. The FROM image is
/// content-addressed by digest; refreshing a moving tag is the caller's
/// responsibility (pull explicitly with the registry client).
pub(crate) async fn pull_into_layout(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<String, EngineBuildError> {
    let reference: Reference = ref_name.parse().map_err(|e: oci_client::ParseError| {
        EngineBuildError::InvalidReference(ref_name.to_string(), e.to_string())
    })?;
    let canonical = reference.whole();
    if layout.lookup_ref(&canonical)?.is_some() {
        debug!(ref_name = %canonical, "FROM image already in layout; skipping pull");
        return Ok(canonical);
    }
    let client = RegistryClient::new();
    // Pick up creds from env / `~/.docker/config.json` (the de-facto
    // OCI registry auth file). Falls back to anonymous when nothing
    // is configured.
    let auth = resolve_auth_for(Some(reference.registry()), &CredentialOverride::default());
    let _ = client.pull(&reference, &auth, layout).await?;
    Ok(canonical)
}

pub(crate) fn resolve_base_image(
    layout: &ImageLayout,
    ref_name: &str,
    architecture: Architecture,
) -> Result<BaseImage, EngineBuildError> {
    use oci_client::manifest::OciManifest;
    use oci_spec::image::{Arch, Os};

    // The target arch as an OCI `Arch`. `oci_arch_string` yields the OCI
    // shorthand (`amd64` / `arm64`), which `Arch::from(&str)` maps to the
    // matching variant, so adding an architecture stays a single
    // `umf_core::Architecture` change.
    let want_arch = Arch::from(architecture.oci_arch_string());

    let entry = layout
        .lookup_ref(ref_name)?
        .ok_or_else(|| RegistryError::NotFound(ref_name.to_string()))?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: OciImageManifest = match serde_json::from_slice::<OciManifest>(&manifest_bytes)? {
        OciManifest::Image(image) => image,
        OciManifest::ImageIndex(index) => {
            // Select the manifest whose platform matches the requested
            // `--platform` arch. Prefer the variant-less match, then any
            // variant of the same arch. No match is an error: silently
            // falling back to the first manifest would pull the wrong arch.
            let chosen = index
                .manifests
                .iter()
                .find(|m| {
                    m.platform.as_ref().is_some_and(|p| {
                        p.os == Os::Linux
                            && p.architecture == want_arch
                            && p.variant.as_deref().is_none_or(|v| v.is_empty())
                    })
                })
                .or_else(|| {
                    index.manifests.iter().find(|m| {
                        m.platform
                            .as_ref()
                            .is_some_and(|p| p.os == Os::Linux && p.architecture == want_arch)
                    })
                })
                .ok_or_else(|| EngineBuildError::NoManifestForPlatform {
                    arch: architecture.oci_arch_string().to_string(),
                })?;
            let child_bytes = layout.read_blob(&chosen.digest)?;
            serde_json::from_slice(&child_bytes)?
        }
    };

    let config_bytes = layout.read_blob(&manifest.config.digest)?;
    let raw_config: serde_json::Value = serde_json::from_slice(&config_bytes)?;
    let image_config = image_config_from_raw(&raw_config, architecture);

    let diff_ids = extract_diff_ids(&raw_config);
    if diff_ids.len() != manifest.layers.len() {
        return Err(EngineBuildError::BaseImageLayerCountMismatch {
            layers: manifest.layers.len(),
            diff_ids: diff_ids.len(),
        });
    }

    let mut layers = Vec::with_capacity(manifest.layers.len());
    for (descriptor, diff_id) in manifest.layers.iter().zip(diff_ids.iter()) {
        let blob = layout.read_blob(&descriptor.digest)?;
        layers.push(LayerSource {
            data: Bytes::from(blob),
            media_type: descriptor.media_type.clone(),
            diff_id: diff_id.clone(),
        });
    }

    Ok(BaseImage {
        layers,
        config: image_config,
    })
}

/// Translate a raw image-config JSON into our [`ImageConfig`].
///
/// The emitted image's `architecture` is the *target* arch (the
/// `--platform` we built for), not whatever the base image's config
/// happened to record. They agree for a matched manifest, but stamping
/// the target keeps the field authoritative even for a single-platform
/// base.
fn image_config_from_raw(raw: &serde_json::Value, architecture: Architecture) -> ImageConfig {
    let architecture = architecture.oci_arch_string().to_string();
    let os = raw
        .get("os")
        .and_then(|v| v.as_str())
        .unwrap_or("linux")
        .to_string();

    let mut container = ContainerConfig::default();
    if let Some(cfg) = raw.get("config") {
        if let Some(env) = cfg.get("Env").and_then(|v| v.as_array()) {
            container.env = env
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(entrypoint) = cfg.get("Entrypoint").and_then(|v| v.as_array()) {
            let argv: Vec<String> = entrypoint
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if !argv.is_empty() {
                container.entrypoint = Some(argv);
            }
        }
        if let Some(cmd) = cfg.get("Cmd").and_then(|v| v.as_array()) {
            let argv: Vec<String> = cmd
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if !argv.is_empty() {
                container.cmd = Some(argv);
            }
        }
        if let Some(wd) = cfg.get("WorkingDir").and_then(|v| v.as_str())
            && !wd.is_empty()
        {
            container.working_dir = Some(wd.to_string());
        }
        if let Some(user) = cfg.get("User").and_then(|v| v.as_str())
            && !user.is_empty()
        {
            container.user = Some(user.to_string());
        }
        if let Some(labels) = cfg.get("Labels").and_then(|v| v.as_object()) {
            let mut out: BTreeMap<String, String> = BTreeMap::new();
            for (k, v) in labels {
                if let Some(s) = v.as_str() {
                    out.insert(k.clone(), s.to_string());
                }
            }
            container.labels = out;
        }
    }

    ImageConfig {
        architecture,
        os,
        created: None,
        author: None,
        container,
        history: Vec::new(),
        umf_type: L0Kind::Container,
        umf_spec: None,
    }
}

fn extract_diff_ids(raw: &serde_json::Value) -> Vec<String> {
    raw.get("rootfs")
        .and_then(|r| r.get("diff_ids"))
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use oci_client::manifest::{
        IMAGE_LAYER_MEDIA_TYPE, ImageIndexEntry, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE,
        OciDescriptor, OciImageIndex, Platform,
    };
    use oci_spec::image::{Arch, Os};
    use serde_json::json;
    use tempfile::tempdir;
    use umf_oci::registry::layout::sha256_digest;

    const IMAGE_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.image.config.v1+json";

    /// Stage a single-arch child image (config + `layers` real layer blobs +
    /// manifest) into `layout` and return the index entry pointing at it, with
    /// `platform` set to `arch`. The arch is recorded in the OCI config's
    /// `architecture` field and `gen` makes layer payloads unique per child so
    /// no two children share a blob digest.
    fn stage_child(
        layout: &ImageLayout,
        arch: &str,
        layers: usize,
        generation: u8,
    ) -> ImageIndexEntry {
        let diff_ids: Vec<String> = (0..layers)
            .map(|i| format!("sha256:diff-{arch}-{generation}-{i}"))
            .collect();
        let config_doc = json!({
            "architecture": arch,
            "os": "linux",
            "config": {},
            "rootfs": { "type": "layers", "diff_ids": diff_ids },
        });
        let config_bytes = serde_json::to_vec(&config_doc).expect("serialize config");
        let config_digest = layout.write_blob(&config_bytes).expect("write config");

        let mut layer_descriptors = Vec::with_capacity(layers);
        for i in 0..layers {
            let payload = format!("layer-{arch}-{generation}-{i}\n").into_bytes();
            let digest = layout.write_blob(&payload).expect("write layer");
            layer_descriptors.push(OciDescriptor {
                media_type: IMAGE_LAYER_MEDIA_TYPE.to_string(),
                digest,
                size: payload.len() as i64,
                urls: None,
                annotations: None,
            });
        }

        let manifest = OciImageManifest {
            schema_version: 2,
            media_type: Some(OCI_IMAGE_MEDIA_TYPE.to_string()),
            config: OciDescriptor {
                media_type: IMAGE_CONFIG_MEDIA_TYPE.to_string(),
                digest: config_digest,
                size: config_bytes.len() as i64,
                urls: None,
                annotations: None,
            },
            layers: layer_descriptors,
            subject: None,
            artifact_type: None,
            annotations: None,
        };
        let manifest_bytes = serde_json::to_vec(&manifest).expect("serialize manifest");
        let manifest_digest = sha256_digest(&manifest_bytes);
        layout
            .write_blob_with_digest(&manifest_bytes, &manifest_digest)
            .expect("write manifest");

        ImageIndexEntry {
            media_type: OCI_IMAGE_MEDIA_TYPE.to_string(),
            digest: manifest_digest,
            size: manifest_bytes.len() as i64,
            platform: Some(Platform {
                architecture: Arch::from(arch),
                os: Os::Linux,
                os_version: None,
                os_features: None,
                variant: None,
                features: None,
            }),
            annotations: None,
        }
    }

    /// Stage a multi-arch index (amd64 + arm64 children, with *different* layer
    /// counts so the selected child is identifiable) under `ref_name`.
    fn stage_multiarch_index(layout: &ImageLayout, ref_name: &str) {
        // amd64 child has 1 layer; arm64 child has 2, so the layer count tells
        // us which manifest resolution picked.
        let amd64 = stage_child(layout, "amd64", 1, 0);
        let arm64 = stage_child(layout, "arm64", 2, 1);
        let index = OciImageIndex {
            schema_version: 2,
            media_type: Some(OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
            manifests: vec![amd64, arm64],
            artifact_type: None,
            annotations: None,
        };
        let bytes = serde_json::to_vec(&index).expect("serialize index");
        let digest = layout.write_blob(&bytes).expect("write index");
        layout
            .upsert_ref(
                ref_name,
                ImageIndexEntry {
                    media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
                    digest,
                    size: bytes.len() as i64,
                    platform: None,
                    annotations: None,
                },
            )
            .expect("upsert ref");
    }

    #[test]
    fn index_selection_picks_requested_arch() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let ref_name = "example.invalid/multi:latest";
        stage_multiarch_index(&layout, ref_name);

        // amd64 → the 1-layer child, config arch amd64.
        let amd =
            resolve_base_image(&layout, ref_name, Architecture::X86_64).expect("resolve amd64");
        assert_eq!(amd.layers.len(), 1, "expected the amd64 (1-layer) manifest");
        assert_eq!(amd.config.architecture, "amd64");

        // arm64 → the 2-layer child, config arch arm64 (the target arch is
        // stamped on the emitted image even though the base agreed).
        let arm =
            resolve_base_image(&layout, ref_name, Architecture::Aarch64).expect("resolve arm64");
        assert_eq!(arm.layers.len(), 2, "expected the arm64 (2-layer) manifest");
        assert_eq!(arm.config.architecture, "arm64");
    }

    #[test]
    fn index_selection_errors_when_arch_absent() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let ref_name = "example.invalid/amd64only:latest";
        // Index with only an amd64 child.
        let amd64 = stage_child(&layout, "amd64", 1, 0);
        let index = OciImageIndex {
            schema_version: 2,
            media_type: Some(OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
            manifests: vec![amd64],
            artifact_type: None,
            annotations: None,
        };
        let bytes = serde_json::to_vec(&index).expect("serialize index");
        let digest = layout.write_blob(&bytes).expect("write index");
        layout
            .upsert_ref(
                ref_name,
                ImageIndexEntry {
                    media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
                    digest,
                    size: bytes.len() as i64,
                    platform: None,
                    annotations: None,
                },
            )
            .expect("upsert ref");

        // Requesting arm64 must error, not silently fall back to amd64.
        // (`BaseImage` isn't `Debug`, so match the Result directly rather
        // than `expect_err`.)
        match resolve_base_image(&layout, ref_name, Architecture::Aarch64) {
            Err(EngineBuildError::NoManifestForPlatform { arch }) => assert_eq!(arch, "arm64"),
            Err(other) => panic!("expected NoManifestForPlatform, got {other:?}"),
            Ok(_) => panic!("expected an error for an unpublished arch, got Ok"),
        }
    }
}
