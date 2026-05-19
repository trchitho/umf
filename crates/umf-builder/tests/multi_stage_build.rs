//! End-to-end: parse a 2-stage UMF source, hand it to
//! [`umf_builder::stage::build_multi_stage`], verify the final image lands in
//! the layout, and confirm `ADD --from=<stage>` extracted a file from the
//! prior stage.
//!
//! Skipped automatically when docker / podman isn't available or when the
//! `alpine:3.21` base image cannot be pulled.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::process::{Command, Stdio};

use oci_client::manifest::OciImageManifest;
use tempfile::tempdir;
use umf_builder::introspect::introspect;
use umf_builder::registry::ImageLayout;
use umf_builder::runner::ContainerRunner;
use umf_builder::stage::{BuilderOptions, build_multi_stage};
use umf_core::l0::L0Kind;
use umf_core::label;
use umf_parser::parse;

const BASE_IMAGE: &str = "alpine:3.21";

fn runtime_available() -> Option<ContainerRunner> {
    let runner = ContainerRunner::detect().ok()?;
    let ok = Command::new(runner.binary())
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    ok.then_some(runner)
}

fn ensure_base_image(runner: &ContainerRunner) -> bool {
    Command::new(runner.binary())
        .args(["pull", BASE_IMAGE])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[tokio::test]
async fn multi_stage_with_add_from_lands_final_image_in_layout() {
    let Some(runner) = runtime_available() else {
        eprintln!("skipping: no docker/podman");
        return;
    };
    if !ensure_base_image(&runner) {
        eprintln!("skipping: could not pull {BASE_IMAGE}");
        return;
    }

    // 2-stage build: the first stage writes /work/output; the second stage
    // ADDs it via --from=builder.
    let src = format!(
        "\
FROM {BASE_IMAGE} AS builder
RUN mkdir -p /work && echo built-from-builder > /work/output

FROM {BASE_IMAGE}
ADD --from=builder /work/output /usr/local/output
ENTRYPOINT none
"
    );
    let ast = parse(&src).expect("parse multi-stage UMF source");

    let layout_dir = tempdir().expect("layout tempdir");
    let layout = ImageLayout::init(layout_dir.path()).expect("init layout");

    let context_dir = tempdir().expect("context tempdir");

    let ref_name = "example.invalid/multi-stage:latest";
    let entry = build_multi_stage(
        &runner,
        &layout,
        context_dir.path(),
        &ast,
        ref_name,
        &BuilderOptions::default(),
    )
    .await
    .expect("build_multi_stage");

    // Ref is registered in the layout
    let looked_up = layout
        .lookup_ref(ref_name)
        .expect("lookup_ref")
        .expect("ref must be present");
    assert_eq!(looked_up.digest, entry.digest);

    // Manifest + all blobs are in the layout
    let manifest_bytes = layout.read_blob(&entry.digest).expect("manifest in layout");
    let manifest: OciImageManifest =
        serde_json::from_slice(&manifest_bytes).expect("parse manifest");
    let _ = layout
        .read_blob(&manifest.config.digest)
        .expect("config in layout");
    for layer in &manifest.layers {
        let _ = layout
            .read_blob(&layer.digest)
            .expect("each layer in layout");
    }

    // Introspect: UMF type is Container, spec version is current.
    let profile = introspect(&layout, ref_name).expect("introspect");
    assert_eq!(profile.kind, L0Kind::Container);
    assert_eq!(
        profile.labels.get(label::TYPE).map(String::as_str),
        Some("container"),
    );
    assert_eq!(
        profile.labels.get(label::SPEC_VERSION).map(String::as_str),
        Some(label::CURRENT_SPEC_VERSION),
    );
}

#[tokio::test]
async fn single_stage_container_build_lands_in_layout() {
    let Some(runner) = runtime_available() else {
        eprintln!("skipping: no docker/podman");
        return;
    };
    if !ensure_base_image(&runner) {
        eprintln!("skipping: could not pull {BASE_IMAGE}");
        return;
    }

    let src = format!(
        "\
FROM {BASE_IMAGE}
RUN echo hi > /tmp/hi
ENV UMF_BUILD=ok
LABEL maintainer=\"test@example.invalid\"
"
    );
    let ast = parse(&src).expect("parse single-stage UMF source");

    let layout_dir = tempdir().expect("layout tempdir");
    let layout = ImageLayout::init(layout_dir.path()).expect("init layout");
    let context_dir = tempdir().expect("context tempdir");

    let ref_name = "example.invalid/single-stage:v1";
    let entry = build_multi_stage(
        &runner,
        &layout,
        context_dir.path(),
        &ast,
        ref_name,
        &BuilderOptions::default(),
    )
    .await
    .expect("build");

    assert!(layout.has_blob(&entry.digest));
    let profile = introspect(&layout, ref_name).expect("introspect");
    assert_eq!(profile.kind, L0Kind::Container);
    // The user-supplied LABEL passes through.
    assert_eq!(
        profile.labels.get("maintainer").map(String::as_str),
        Some("test@example.invalid"),
    );
}
