//! Round-trip test: synthesise a minimal OCI image in a local layout, push it
//! to a `registry:2` container running on a random host port, pull it back into
//! a fresh layout, and verify the manifest digest survives byte-for-byte.
//!
//! Skipped automatically when Docker is unavailable: this is the spec's
//! defining acceptance criterion for #9, but most contributor laptops and CI
//! runners do not always have a Docker daemon at hand. The skip prints a
//! reason so the omission is visible.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use oci_client::Reference;
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::manifest::{
    IMAGE_LAYER_MEDIA_TYPE, ImageIndexEntry, OCI_IMAGE_MEDIA_TYPE, OciDescriptor, OciImageManifest,
};
use oci_client::secrets::RegistryAuth;
use tempfile::tempdir;
use umf_builder::registry::{ImageLayout, RegistryClient, sha256_digest};

/// Skip the test gracefully when Docker is not usable on the host.
fn docker_available() -> bool {
    Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// A `registry:2` container, dropped on scope exit.
struct LocalRegistry {
    container_id: String,
    host_port: u16,
}

impl LocalRegistry {
    fn start() -> Self {
        // Pre-pull the image so the `docker run` below is fast and deterministic.
        let _ = Command::new("docker")
            .args(["pull", "registry:2"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();

        let output = Command::new("docker")
            .args(["run", "-d", "--rm", "-P", "registry:2"])
            .output()
            .expect("docker run failed to spawn");
        assert!(
            output.status.success(),
            "docker run failed: {}",
            String::from_utf8_lossy(&output.stderr),
        );
        let container_id = String::from_utf8_lossy(&output.stdout).trim().to_string();

        let host_port = resolve_published_port(&container_id, 5000);
        let registry = Self {
            container_id,
            host_port,
        };
        registry.wait_for_ready(Duration::from_secs(15));
        registry
    }

    fn endpoint(&self) -> String {
        format!("localhost:{}", self.host_port)
    }

    fn wait_for_ready(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let url = format!("http://{}/v2/", self.endpoint());
        while Instant::now() < deadline {
            let res = Command::new("curl")
                .args(["-fsS", "-o", "/dev/null", &url])
                .status();
            if matches!(res, Ok(s) if s.success()) {
                return;
            }
            sleep(Duration::from_millis(200));
        }
        panic!("registry did not become ready within {timeout:?}");
    }
}

impl Drop for LocalRegistry {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["kill", &self.container_id])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn resolve_published_port(container_id: &str, container_port: u16) -> u16 {
    let out = Command::new("docker")
        .args(["port", container_id, &format!("{container_port}/tcp")])
        .output()
        .expect("docker port failed to spawn");
    assert!(
        out.status.success(),
        "docker port failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Output is one or more lines like "0.0.0.0:32768" or "[::]:32768".
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in stdout.lines() {
        if let Some(port) = line.rsplit(':').next()
            && let Ok(n) = port.trim().parse::<u16>()
        {
            return n;
        }
    }
    panic!("could not parse docker port output: {stdout:?}");
}

/// Synthesise a tiny OCI image directly in the layout and return its ref entry.
///
/// Returns `(reference_name, manifest_digest)`. The reference name is what we
/// pass to `RegistryClient::push` and what we recover via `lookup_ref`.
fn stage_synthetic_image(layout: &ImageLayout, ref_name: &str) -> (String, String) {
    let layer = b"hello from umf integration test\n";
    let layer_digest = layout.write_blob(layer).expect("write layer");

    let config_doc = serde_json::json!({
        "architecture": "amd64",
        "os": "linux",
        "config": {},
        "rootfs": {
            "type": "layers",
            "diff_ids": [layer_digest],
        },
    });
    let config_bytes = serde_json::to_vec(&config_doc).expect("serialize config");
    let config_digest = layout.write_blob(&config_bytes).expect("write config");

    let manifest = OciImageManifest {
        schema_version: 2,
        media_type: Some(OCI_IMAGE_MEDIA_TYPE.to_string()),
        config: OciDescriptor {
            media_type: oci_client::manifest::IMAGE_CONFIG_MEDIA_TYPE.to_string(),
            digest: config_digest,
            size: config_bytes.len() as i64,
            urls: None,
            annotations: None,
        },
        layers: vec![OciDescriptor {
            media_type: IMAGE_LAYER_MEDIA_TYPE.to_string(),
            digest: layer_digest,
            size: layer.len() as i64,
            urls: None,
            annotations: None,
        }],
        subject: None,
        artifact_type: None,
        annotations: None,
    };
    let manifest_bytes = serde_json::to_vec(&manifest).expect("serialize manifest");
    let manifest_digest = sha256_digest(&manifest_bytes);
    layout
        .write_blob_with_digest(&manifest_bytes, &manifest_digest)
        .expect("write manifest blob");

    let mut annotations = BTreeMap::new();
    annotations.insert("org.imagilux.umf.test".to_string(), "true".to_string());
    layout
        .upsert_ref(
            ref_name,
            ImageIndexEntry {
                media_type: OCI_IMAGE_MEDIA_TYPE.to_string(),
                digest: manifest_digest.clone(),
                size: manifest_bytes.len() as i64,
                platform: None,
                annotations: Some(annotations),
            },
        )
        .expect("upsert ref");

    (ref_name.to_string(), manifest_digest)
}

fn http_client_for(endpoint: &str) -> RegistryClient {
    let cfg = ClientConfig {
        protocol: ClientProtocol::HttpsExcept(vec![endpoint.to_string()]),
        ..Default::default()
    };
    RegistryClient::with_config(cfg)
}

#[tokio::test]
async fn synthetic_image_round_trips_through_registry_2() {
    if !docker_available() {
        eprintln!("skipping: docker unavailable");
        return;
    }

    let registry = LocalRegistry::start();
    let endpoint = registry.endpoint();
    let client = http_client_for(&endpoint);

    // ── Stage a synthetic image in a source layout ────────────────────────
    let src_dir = tempdir().expect("src tempdir");
    let src = ImageLayout::init(src_dir.path()).expect("init src");
    let local_ref = format!("{endpoint}/umf-it/round-trip:latest");
    let (_, source_manifest_digest) = stage_synthetic_image(&src, &local_ref);

    // ── Push to the local registry ────────────────────────────────────────
    let registry_ref: Reference = local_ref.parse().expect("parse reference");
    client
        .push(&registry_ref, &local_ref, &src, &RegistryAuth::Anonymous)
        .await
        .expect("push");

    // ── Pull back into a fresh layout ─────────────────────────────────────
    let dst_dir = tempdir().expect("dst tempdir");
    let dst = ImageLayout::init(dst_dir.path()).expect("init dst");
    let pulled = client
        .pull(&registry_ref, &RegistryAuth::Anonymous, &dst)
        .await
        .expect("pull");

    // ── Verify manifest digest survives byte-for-byte ─────────────────────
    assert_eq!(
        pulled.digest, source_manifest_digest,
        "round-trip should preserve the manifest digest"
    );

    // ── Verify every referenced blob is present and digest-valid in dst ──
    let manifest_bytes = dst.read_blob(&pulled.digest).expect("read pulled manifest");
    let manifest: OciImageManifest =
        serde_json::from_slice(&manifest_bytes).expect("parse pulled manifest");
    let _ = dst
        .read_blob(&manifest.config.digest)
        .expect("config blob present in dst");
    for layer in &manifest.layers {
        let _ = dst
            .read_blob(&layer.digest)
            .expect("layer blob present in dst");
    }

    // ── Verify the source layout still resolves the ref ──────────────────
    let src_entry = src.lookup_ref(&local_ref).expect("lookup").expect("found");
    assert_eq!(src_entry.digest, source_manifest_digest);
}
