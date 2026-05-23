//! Importers for `docker save`-style and `oci-archive`-style tar archives.
//!
//! Both shapes carry the same information (a manifest, a config, one or more
//! layer blobs) but differ in on-disk layout:
//!
//! * **OCI archive** — `oci-layout` + `index.json` at the root, blobs under
//!   `blobs/sha256/<hex>`. Layers are already gzipped.
//! * **docker-archive** (legacy `docker save` format) — `manifest.json` at
//!   the root, layer blobs at non-content-addressed paths (`<sha>/layer.tar`)
//!   and uncompressed.
//!
//! Both flow through [`emit_image`](crate::image::emit_image) so the
//! resulting layout entry carries the UMF `org.imagilux.umf.type` and
//! `org.imagilux.umf.spec_version` labels regardless of the source.
//!
//! This module exists because the current docker-dispatch build path
//! (`umf-builder`) runs `docker save` and feeds the resulting tar back in —
//! it is the bridge between docker's on-disk output and the UMF cache. When
//! the UMF-native engine ships (#75–#79), the docker-archive path can be
//! retired; the OCI-archive path is still useful for general interop.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use oci_client::manifest::{
    IMAGE_LAYER_GZIP_MEDIA_TYPE, ImageIndexEntry, OciImageIndex, OciImageManifest,
};
use tracing::debug;
use umf_core::l0::L0Kind;
use umf_core::label;

use crate::image::{ContainerConfig, HistoryEntry, ImageConfig, LayerSource, emit_image};
use crate::registry::ImageLayout;
use crate::registry::error::RegistryError;
use crate::registry::layout::sha256_digest;

/// Read a tar archive at `archive_path` and import its image content into
/// `layout` under `ref_name`.
///
/// Auto-detects OCI-archive vs docker-archive by checking for the marker
/// members at the root. Distinguishes itself from
/// [`crate::registry::client::RegistryClient::pull`] by working off a local
/// file rather than a remote registry — useful for ingesting what other
/// tools (`docker save`, `skopeo copy --format oci`) produce.
///
/// # Errors
/// Returns a [`RegistryError`] if the archive can't be opened, its shape is
/// invalid (neither OCI nor docker form), or any blob fails to write into
/// `layout`.
pub fn import_oci_archive_into_layout(
    archive_path: &Path,
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<ImageIndexEntry, RegistryError> {
    let bytes = fs::read(archive_path)?;
    let members = collect_tar_members(&bytes)?;

    if members.contains_key("oci-layout") && members.contains_key("index.json") {
        import_oci_layout_archive(&members, layout, ref_name)
    } else if members.contains_key("manifest.json") {
        import_docker_archive(&members, layout, ref_name)
    } else {
        Err(RegistryError::InvalidLayout(
            "archive has neither oci-layout nor manifest.json at root".into(),
        ))
    }
}

fn import_oci_layout_archive(
    members: &BTreeMap<String, Vec<u8>>,
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<ImageIndexEntry, RegistryError> {
    // OCI archive layers are already gzipped — we recover layer bytes + diff_ids
    // from the manifest + config and route through emit_image so the resulting
    // layout entry carries the UMF labels (org.imagilux.umf.type / .spec).
    let index_bytes = members
        .get("index.json")
        .ok_or_else(|| RegistryError::InvalidLayout("missing index.json".into()))?;
    let index: OciImageIndex = serde_json::from_slice(index_bytes)?;
    let first = index
        .manifests
        .first()
        .ok_or_else(|| RegistryError::InvalidLayout("index.json has no manifests".into()))?;
    let manifest_bytes = lookup_blob(members, &first.digest)?;
    let manifest: OciImageManifest = serde_json::from_slice(manifest_bytes)?;
    let config_bytes = lookup_blob(members, &manifest.config.digest)?;
    let config_value: serde_json::Value = serde_json::from_slice(config_bytes)?;

    let diff_ids = extract_diff_ids(&config_value);
    if diff_ids.len() != manifest.layers.len() {
        return Err(RegistryError::InvalidLayout(format!(
            "OCI archive layer count {} != diff_ids count {}",
            manifest.layers.len(),
            diff_ids.len(),
        )));
    }

    let mut layer_sources = Vec::with_capacity(manifest.layers.len());
    for (descriptor, diff_id) in manifest.layers.iter().zip(diff_ids.iter()) {
        let blob = lookup_blob(members, &descriptor.digest)?;
        layer_sources.push(LayerSource {
            data: Bytes::from(blob.clone()),
            media_type: descriptor.media_type.clone(),
            diff_id: diff_id.clone(),
        });
    }

    let image_config = config_from_docker_config_value(&config_value);
    emit_image(layout, &layer_sources, &image_config, ref_name)
}

fn import_docker_archive(
    members: &BTreeMap<String, Vec<u8>>,
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<ImageIndexEntry, RegistryError> {
    // docker-archive layout (legacy):
    //   manifest.json — [{ Config: "<sha>.json", Layers: ["<sha>/layer.tar", ...], RepoTags: [...] }]
    //   <sha>.json — the image config
    //   <sha>/layer.tar — the layer, uncompressed
    //
    // Translation: gzip each layer (recomputing the compressed digest),
    // synthesise an OCI image manifest pointing at the config + gzipped
    // layers, write everything to the layout.

    #[derive(serde::Deserialize)]
    struct DockerManifestEntry {
        #[serde(rename = "Config")]
        config: String,
        #[serde(rename = "Layers")]
        layers: Vec<String>,
    }

    let manifest_bytes = members
        .get("manifest.json")
        .ok_or_else(|| RegistryError::InvalidLayout("missing manifest.json".into()))?;
    let entries: Vec<DockerManifestEntry> = serde_json::from_slice(manifest_bytes)?;
    let entry = entries
        .first()
        .ok_or_else(|| RegistryError::InvalidLayout("manifest.json has no entries".into()))?;

    let config_bytes = members.get(&entry.config).ok_or_else(|| {
        RegistryError::InvalidLayout(format!("config {} not in archive", entry.config))
    })?;
    let config_value: serde_json::Value = serde_json::from_slice(config_bytes)?;
    let diff_ids = extract_diff_ids(&config_value);
    if diff_ids.len() != entry.layers.len() {
        return Err(RegistryError::InvalidLayout(format!(
            "docker-archive layer count {} != diff_ids count {}",
            entry.layers.len(),
            diff_ids.len(),
        )));
    }

    let mut layer_sources = Vec::with_capacity(entry.layers.len());
    for (path, diff_id) in entry.layers.iter().zip(diff_ids.iter()) {
        let uncompressed = members
            .get(path)
            .ok_or_else(|| RegistryError::InvalidLayout(format!("layer {path} not in archive")))?;
        let gz = gzip_bytes(uncompressed)?;
        layer_sources.push(LayerSource {
            data: Bytes::from(gz),
            media_type: IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string(),
            diff_id: diff_id.clone(),
        });
    }

    let image_config = config_from_docker_config_value(&config_value);
    emit_image(layout, &layer_sources, &image_config, ref_name)
}

fn extract_diff_ids(config_value: &serde_json::Value) -> Vec<String> {
    config_value
        .get("rootfs")
        .and_then(|r| r.get("diff_ids"))
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Translate a docker / OCI image-config JSON document into our public
/// [`ImageConfig`] so the resulting layout entry has the same runtime-config
/// metadata as the source image, plus the UMF labels injected by
/// [`emit_image`].
fn config_from_docker_config_value(config_value: &serde_json::Value) -> ImageConfig {
    let architecture = config_value
        .get("architecture")
        .and_then(|v| v.as_str())
        .unwrap_or("amd64")
        .to_string();
    let os = config_value
        .get("os")
        .and_then(|v| v.as_str())
        .unwrap_or("linux")
        .to_string();

    let mut container = ContainerConfig::default();
    if let Some(cfg) = config_value.get("config") {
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
            for (k, v) in labels {
                if let Some(s) = v.as_str() {
                    // emit_image re-injects the UMF type/spec labels, so skip them
                    // here to avoid leaving a stale value behind.
                    if k == label::TYPE || k == label::SPEC_VERSION {
                        continue;
                    }
                    container.labels.insert(k.clone(), s.to_string());
                }
            }
        }
    }

    // Carry the upstream image's per-step `history` through to the OCI
    // image config we'll write out. Registry UIs (zot, Harbor, Artifactory)
    // surface `history[i].created_by` as the layer's "Command" — preserving
    // it is what makes those UIs informative rather than blank.
    let history = config_value
        .get("history")
        .and_then(|v| v.as_array())
        .map(|entries| {
            entries
                .iter()
                .map(|entry| HistoryEntry {
                    created: entry
                        .get("created")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    created_by: entry
                        .get("created_by")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    author: entry
                        .get("author")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    comment: entry
                        .get("comment")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    empty_layer: entry
                        .get("empty_layer")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();

    ImageConfig {
        architecture,
        os,
        created: None,
        author: None,
        container,
        history,
        umf_type: L0Kind::Container,
        umf_spec: None,
    }
}

fn lookup_blob<'a>(
    members: &'a BTreeMap<String, Vec<u8>>,
    digest: &str,
) -> Result<&'a Vec<u8>, RegistryError> {
    let hex = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| RegistryError::MalformedDigest(digest.to_string()))?;
    members
        .get(&format!("blobs/sha256/{hex}"))
        .ok_or_else(|| RegistryError::InvalidLayout(format!("blob {digest} missing from archive")))
}

fn collect_tar_members(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, RegistryError> {
    let mut out = BTreeMap::new();
    let mut archive = tar::Archive::new(bytes);
    for entry in archive.entries()? {
        use std::io::Read as _;
        let mut entry = entry?;
        let path = entry
            .path()?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_string();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        out.insert(path, buf);
    }
    Ok(out)
}

fn gzip_bytes(input: &[u8]) -> Result<Vec<u8>, RegistryError> {
    use std::io::Write as _;
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut encoder = GzEncoder::new(&mut out, Compression::default());
    encoder.write_all(input)?;
    encoder.finish()?;
    let _ = sha256_digest(&out); // sanity: produces a digest
    debug!("gzipped {} bytes -> {} bytes", input.len(), out.len());
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn config_from_docker_carries_history_entries() {
        // Shape Docker emits: `history` is an array next to `config` / `rootfs`,
        // not inside `config`. Entries may carry `empty_layer: true` (for
        // metadata-only steps) or omit it.
        let value = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {
                "Env": ["PATH=/usr/bin"],
                "Cmd": ["/bin/sh"]
            },
            "history": [
                {
                    "created": "2024-02-01T00:00:00Z",
                    "created_by": "/bin/sh -c #(nop) ADD file:abc in /"
                },
                {
                    "created": "2024-02-01T00:00:01Z",
                    "created_by": "/bin/sh -c apk add --no-cache curl"
                },
                {
                    "created": "2024-02-01T00:00:02Z",
                    "created_by": "/bin/sh -c #(nop) LABEL maintainer=upstream",
                    "empty_layer": true
                }
            ]
        });
        let cfg = config_from_docker_config_value(&value);
        assert_eq!(cfg.history.len(), 3);
        assert_eq!(
            cfg.history[0].created.as_deref(),
            Some("2024-02-01T00:00:00Z")
        );
        assert_eq!(
            cfg.history[1].created_by.as_deref(),
            Some("/bin/sh -c apk add --no-cache curl")
        );
        assert!(!cfg.history[0].empty_layer);
        assert!(!cfg.history[1].empty_layer);
        assert!(cfg.history[2].empty_layer);
    }

    #[test]
    fn config_from_docker_omits_history_when_absent() {
        let value = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {}
        });
        let cfg = config_from_docker_config_value(&value);
        assert!(cfg.history.is_empty());
    }
}
