//! OCI image-index (multi-arch) authoring + per-arch selection.
//!
//! The producer-side counterpart to the index *consume* path in
//! [`crate::registry::RegistryClient::pull`]: given a set of already-built
//! per-arch image manifests (each emitted by [`super::emit_image`] and already
//! present in the layout), assemble a valid
//! `application/vnd.oci.image.index.v1+json` whose `manifests[].platform` is
//! populated, write it into the layout, and register it under a ref name. The
//! emitted index is immediately consumable by
//! [`crate::registry::RegistryClient::push`] (which already pushes each child
//! manifest tree first) and by external tooling (`skopeo inspect`, `crane`).
//!
//! ## Reproducibility
//!
//! Byte reproducibility is a hard `umf-oci` invariant. For the index it is
//! maintained by:
//!
//! * **Deterministic child order** — [`emit_index`] sorts children by
//!   `(os, architecture, variant, digest)` before serialising, so the same set
//!   of children in any input order yields the byte-identical index manifest
//!   (and therefore the same index digest).
//! * No implicit timestamps — an index carries none.
//! * `BTreeMap` annotations (none are written here, but the field stays stable).

use oci_client::manifest::{
    ImageIndexEntry, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE, OciImageIndex, Platform,
};
use oci_spec::image::{Arch, Os};

use crate::registry::ImageLayout;
use crate::registry::error::RegistryError;
use crate::registry::layout::sha256_digest;

/// One child of an image index: an already-built per-arch manifest plus the
/// platform it targets.
///
/// The `manifest_digest` must already resolve to an image manifest in the
/// layout (the typical producer flow runs `umf build --platform=…` once per
/// arch, each writing its manifest + blobs into the same layout, then composes
/// them here). [`emit_index`] reads each referenced manifest blob to learn its
/// byte length for the descriptor `size`, which also doubles as a presence /
/// integrity check.
#[derive(Debug, Clone)]
pub struct IndexChild {
    /// Platform descriptor (`os` / `architecture` / optional `variant`) written
    /// verbatim into the index entry. Drive it from
    /// [`platform_for`] so the strings stay OCI-shaped.
    pub platform: Platform,
    /// Digest of the per-arch image manifest, `sha256:<hex>`.
    pub manifest_digest: String,
}

/// Build a minimal linux platform descriptor for `arch`.
///
/// `arch` is the OCI architecture shorthand (`"amd64"`, `"arm64"`, …) as
/// produced by [`umf_core::architecture::Architecture::oci_arch_string`];
/// unknown values are preserved verbatim via [`Arch::from`] /
/// [`Os::from`] (the `Other(String)` variants), never rejected, so the index
/// stays expressible for arches UMF does not special-case.
#[must_use]
pub fn platform_for(os: &str, arch: &str) -> Platform {
    Platform {
        architecture: Arch::from(arch),
        os: Os::from(os),
        os_version: None,
        os_features: None,
        variant: None,
        features: None,
    }
}

/// Assemble an `application/vnd.oci.image.index.v1+json` from `children`, write
/// it into `layout`, and register it under `ref_name`.
///
/// Each child's manifest must already be present in `layout`; this never pulls.
/// Children are sorted (see the module-level reproducibility note) so the
/// emitted index is byte-for-byte identical for a given child set regardless of
/// input order. Returns the descriptor recorded in `index.json` for the index
/// manifest itself, the same shape [`super::emit_image`] returns for a single
/// image.
///
/// # Errors
/// * [`RegistryError::InvalidLayout`] when `children` is empty (an index with
///   no manifests is legal per spec but useless as a build output, and almost
///   always a caller bug).
/// * [`RegistryError`] (I/O / not-found) when a child manifest digest is absent
///   from the layout.
pub fn emit_index(
    layout: &ImageLayout,
    children: &[IndexChild],
    ref_name: &str,
) -> Result<ImageIndexEntry, RegistryError> {
    if children.is_empty() {
        return Err(RegistryError::InvalidLayout(
            "cannot emit an image index with no child manifests".to_string(),
        ));
    }

    // Build the entries, reading each child manifest blob to learn its size
    // (and prove it is in the layout). The media type is the OCI image-manifest
    // type — these children are single-arch images produced by `emit_image`.
    let mut entries = Vec::with_capacity(children.len());
    for child in children {
        let manifest_bytes = layout.read_blob(&child.manifest_digest)?;
        entries.push(ImageIndexEntry {
            media_type: OCI_IMAGE_MEDIA_TYPE.to_string(),
            digest: child.manifest_digest.clone(),
            size: manifest_bytes.len() as i64,
            platform: Some(child.platform.clone()),
            annotations: None,
        });
    }

    // Deterministic order ⇒ reproducible index bytes. Sort by the platform's
    // human-facing identity (os, arch, variant) and break ties on digest so two
    // children that somehow share a platform still order stably.
    entries.sort_by_key(platform_sort_key);

    let index = OciImageIndex {
        schema_version: 2,
        media_type: Some(OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
        manifests: entries,
        artifact_type: None,
        annotations: None,
    };
    let index_bytes = serde_json::to_vec(&index)?;
    let index_digest = sha256_digest(&index_bytes);
    layout.write_blob_with_digest(&index_bytes, &index_digest)?;

    let entry = ImageIndexEntry {
        media_type: OCI_IMAGE_INDEX_MEDIA_TYPE.to_string(),
        digest: index_digest,
        size: index_bytes.len() as i64,
        platform: None,
        annotations: None,
    };
    layout.upsert_ref(ref_name, entry.clone())?;
    Ok(entry)
}

/// Stable sort key for an index entry: `(os, arch, variant, digest)` rendered
/// as strings. `Arch` / `Os` `Display` is the OCI-canonical spelling, so the
/// key is independent of the in-memory enum order.
fn platform_sort_key(entry: &ImageIndexEntry) -> (String, String, String, String) {
    let (os, arch, variant) = match &entry.platform {
        Some(p) => (
            p.os.to_string(),
            p.architecture.to_string(),
            p.variant.clone().unwrap_or_default(),
        ),
        None => (String::new(), String::new(), String::new()),
    };
    (os, arch, variant, entry.digest.clone())
}

/// Select the child image-manifest digest in an index that matches `arch`
/// (linux only).
///
/// Mirrors the container base-image resolver in
/// `umf-builder::engine_build::base_image`: prefer the variant-less match for
/// the requested arch, then any variant of the same arch. Returns `None` when
/// no child targets the arch (the caller turns that into a clear error rather
/// than silently falling back to the first child, which would consume the
/// wrong architecture).
#[must_use]
pub fn select_manifest_for_arch<'a>(
    index: &'a OciImageIndex,
    arch: &str,
) -> Option<&'a ImageIndexEntry> {
    let want = Arch::from(arch);
    index
        .manifests
        .iter()
        .find(|m| {
            m.platform.as_ref().is_some_and(|p| {
                p.os == Os::Linux
                    && p.architecture == want
                    && p.variant.as_deref().is_none_or(str::is_empty)
            })
        })
        .or_else(|| {
            index.manifests.iter().find(|m| {
                m.platform
                    .as_ref()
                    .is_some_and(|p| p.os == Os::Linux && p.architecture == want)
            })
        })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::image::{ContainerConfig, ImageConfig, emit_image};
    use std::collections::BTreeMap;
    use tempfile::tempdir;
    use umf_core::l0::L0Kind;

    /// Emit a synthetic single-arch image (zero layers, arch-stamped config)
    /// under a per-arch ref and return its manifest digest.
    fn emit_arch_image(layout: &ImageLayout, oci_arch: &str) -> String {
        let cfg = ImageConfig {
            architecture: oci_arch.to_string(),
            os: "linux".to_string(),
            container: ContainerConfig {
                // A per-arch marker in a label so a round-tripped child is
                // identifiable after selection.
                labels: BTreeMap::from([("arch.marker".to_string(), oci_arch.to_string())]),
                ..ContainerConfig::default()
            },
            umf_type: L0Kind::Container,
            ..ImageConfig::default()
        };
        let entry = emit_image(
            layout,
            &[],
            &cfg,
            &format!("example.invalid/app:{oci_arch}"),
        )
        .expect("emit per-arch image");
        entry.digest
    }

    fn two_arch_children(layout: &ImageLayout) -> Vec<IndexChild> {
        let amd = emit_arch_image(layout, "amd64");
        let arm = emit_arch_image(layout, "arm64");
        vec![
            IndexChild {
                platform: platform_for("linux", "amd64"),
                manifest_digest: amd,
            },
            IndexChild {
                platform: platform_for("linux", "arm64"),
                manifest_digest: arm,
            },
        ]
    }

    #[test]
    fn emit_index_writes_two_platform_tagged_descriptors() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let children = two_arch_children(&layout);
        let entry = emit_index(&layout, &children, "example.invalid/app:multi").expect("emit");

        assert_eq!(entry.media_type, OCI_IMAGE_INDEX_MEDIA_TYPE);
        assert!(layout.has_blob(&entry.digest));

        let index_bytes = layout.read_blob(&entry.digest).expect("index blob");
        let index: OciImageIndex = serde_json::from_slice(&index_bytes).expect("parse index");
        assert_eq!(index.schema_version, 2);
        assert_eq!(index.manifests.len(), 2);
        // Every child carries a platform with os/architecture populated.
        for m in &index.manifests {
            let p = m.platform.as_ref().expect("platform present");
            assert_eq!(p.os, Os::Linux);
            assert!(matches!(p.architecture, Arch::Amd64 | Arch::ARM64));
            assert_eq!(m.media_type, OCI_IMAGE_MEDIA_TYPE);
        }
    }

    #[test]
    fn emit_index_is_byte_reproducible_regardless_of_child_order() {
        // Two fresh layouts get byte-identical child images (same inputs ⇒ same
        // digests); composing them in opposite input orders must still yield the
        // same index digest, because `emit_index` sorts deterministically.
        let dir_a = tempdir().expect("a");
        let layout_a = ImageLayout::init(dir_a.path()).expect("init a");
        let children_a = two_arch_children(&layout_a);
        let entry_a = emit_index(&layout_a, &children_a, "x:multi").expect("emit a");

        let dir_b = tempdir().expect("b");
        let layout_b = ImageLayout::init(dir_b.path()).expect("init b");
        let mut children_b = two_arch_children(&layout_b);
        children_b.reverse();
        let entry_b = emit_index(&layout_b, &children_b, "x:multi").expect("emit b");

        assert_eq!(
            entry_a.digest, entry_b.digest,
            "index digest must be independent of child input order",
        );
    }

    #[test]
    fn emit_index_rejects_empty_children() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = emit_index(&layout, &[], "x:empty").expect_err("must reject");
        assert!(
            matches!(err, RegistryError::InvalidLayout(_)),
            "got {err:?}"
        );
    }

    #[test]
    fn emit_index_errors_on_missing_child_blob() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let child = IndexChild {
            platform: platform_for("linux", "amd64"),
            manifest_digest:
                "sha256:0000000000000000000000000000000000000000000000000000000000000000"
                    .to_string(),
        };
        let err = emit_index(&layout, std::slice::from_ref(&child), "x:dangling")
            .expect_err("absent child");
        // read_blob on a missing digest surfaces as an I/O error.
        assert!(matches!(err, RegistryError::Io(_)), "got {err:?}");
    }

    #[test]
    fn select_manifest_picks_requested_arch() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let children = two_arch_children(&layout);
        let amd_digest = children[0].manifest_digest.clone();
        let arm_digest = children[1].manifest_digest.clone();
        let entry = emit_index(&layout, &children, "x:multi").expect("emit");

        let index_bytes = layout.read_blob(&entry.digest).expect("index blob");
        let index: OciImageIndex = serde_json::from_slice(&index_bytes).expect("parse");

        let amd = select_manifest_for_arch(&index, "amd64").expect("amd selected");
        assert_eq!(amd.digest, amd_digest);
        let arm = select_manifest_for_arch(&index, "arm64").expect("arm selected");
        assert_eq!(arm.digest, arm_digest);
        assert!(
            select_manifest_for_arch(&index, "riscv64").is_none(),
            "absent arch must not fall back",
        );
    }

    #[test]
    fn selected_child_round_trips_to_its_arch_config() {
        // End-to-end at the library level: emit index → select per arch → read
        // the selected child's config → confirm it is the matching arch's image
        // (its arch-marker label + architecture field).
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let children = two_arch_children(&layout);
        let entry = emit_index(&layout, &children, "x:multi").expect("emit");
        let index: OciImageIndex =
            serde_json::from_slice(&layout.read_blob(&entry.digest).expect("blob")).expect("parse");

        for arch in ["amd64", "arm64"] {
            let chosen = select_manifest_for_arch(&index, arch).expect("selected");
            let m: oci_client::manifest::OciImageManifest =
                serde_json::from_slice(&layout.read_blob(&chosen.digest).expect("child manifest"))
                    .expect("parse child");
            let cfg: serde_json::Value =
                serde_json::from_slice(&layout.read_blob(&m.config.digest).expect("config"))
                    .expect("parse config");
            assert_eq!(cfg.get("architecture").and_then(|v| v.as_str()), Some(arch));
            assert_eq!(
                cfg.pointer("/config/Labels/arch.marker")
                    .and_then(|v| v.as_str()),
                Some(arch),
            );
        }
    }

    /// Full distribution round-trip: emit an index in layout A, `push` it to the
    /// in-process distribution server, `pull` it into a fresh layout B, and
    /// confirm both arches survive with correct per-arch selection. Exercises
    /// the index branch of `RegistryClient::{push,pull}` end to end.
    #[cfg(feature = "test-server")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn index_round_trips_through_test_registry() {
        use crate::registry::RegistryClient;
        use crate::test_registry::TestRegistry;
        use oci_client::Reference;
        use oci_client::client::{ClientConfig, ClientProtocol};
        use oci_client::secrets::RegistryAuth;

        let registry = TestRegistry::start().await.expect("start test registry");
        let endpoint = registry.endpoint().to_string();

        // Producer layout: two per-arch images + the composed index.
        let dir_a = tempdir().expect("layout a");
        let layout_a = ImageLayout::init(dir_a.path()).expect("init a");
        let children = two_arch_children(&layout_a);
        let amd_digest = children[0].manifest_digest.clone();
        let arm_digest = children[1].manifest_digest.clone();
        let ref_name = format!("{endpoint}/app:multi");
        emit_index(&layout_a, &children, &ref_name).expect("emit index");

        // Plain-HTTP client (the test server speaks HTTP on 127.0.0.1).
        let client = RegistryClient::with_config(ClientConfig {
            protocol: ClientProtocol::Http,
            ..Default::default()
        });
        let reference: Reference = ref_name.parse().expect("parse reference");

        client
            .push(&reference, &ref_name, &layout_a, &RegistryAuth::Anonymous)
            .await
            .expect("push index");

        // Consumer layout: pull the index (and every child manifest tree) back.
        let dir_b = tempdir().expect("layout b");
        let layout_b = ImageLayout::init(dir_b.path()).expect("init b");
        let pulled = client
            .pull(&reference, &RegistryAuth::Anonymous, &layout_b)
            .await
            .expect("pull index");
        assert_eq!(pulled.media_type, OCI_IMAGE_INDEX_MEDIA_TYPE);

        // The pulled index resolves per-arch to the same child manifests, and
        // the child blobs are present in the fresh layout.
        let index: OciImageIndex =
            serde_json::from_slice(&layout_b.read_blob(&pulled.digest).expect("index blob"))
                .expect("parse pulled index");
        let amd = select_manifest_for_arch(&index, "amd64").expect("amd present");
        let arm = select_manifest_for_arch(&index, "arm64").expect("arm present");
        assert_eq!(amd.digest, amd_digest);
        assert_eq!(arm.digest, arm_digest);
        assert!(layout_b.has_blob(&amd.digest), "amd child manifest pulled");
        assert!(layout_b.has_blob(&arm.digest), "arm child manifest pulled");

        registry.shutdown().await;
    }
}
