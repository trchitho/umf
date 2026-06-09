//! Unit tests for the `engine_build` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use tempfile::TempDir;
use umf_parser::parse;

#[tokio::test]
async fn build_single_stage_rejects_multi_stage_input() {
    let src = "FROM alpine:3.21\nRUN echo a\n\nFROM scratch\nRUN echo b\n";
    let ast = parse(src).expect("parse");
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    let err = build_single_stage(
        &layout,
        std::path::Path::new("."),
        &ast,
        "example.invalid/x:1",
        &EngineBuildOptions::default(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, EngineBuildError::MultiStageNotSupported),
        "expected MultiStageNotSupported, got {err:?}",
    );
}

#[tokio::test]
async fn add_from_unknown_stage_is_rejected() {
    // ADD --from=builder references nothing.
    let src = "FROM alpine:3.21\nADD --from=builder /a /b\n";
    let ast = parse(src).expect("parse");
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    let err = build(
        &layout,
        std::path::Path::new("."),
        &ast,
        "example.invalid/x:1",
        &EngineBuildOptions::default(),
    )
    .await
    .unwrap_err();
    match err {
        EngineBuildError::AddFromUnknownStage { stage } => {
            assert_eq!(stage, "builder");
        }
        other => panic!("expected AddFromUnknownStage, got {other:?}"),
    }
}

#[tokio::test]
async fn add_from_forward_reference_is_rejected() {
    // Stage 1 (unnamed) references "builder" — which is declared LATER
    // as the second stage. Should error before any execution.
    let src = "\
FROM alpine:3.21
ADD --from=builder /work/output /usr/local/bin/app

FROM debian:bookworm AS builder
RUN make
";
    let ast = parse(src).expect("parse");
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    let err = build(
        &layout,
        std::path::Path::new("."),
        &ast,
        "example.invalid/x:1",
        &EngineBuildOptions::default(),
    )
    .await
    .unwrap_err();
    match err {
        EngineBuildError::AddFromForwardReference { stage } => {
            assert_eq!(stage, "builder");
        }
        other => panic!("expected AddFromForwardReference, got {other:?}"),
    }
}

#[tokio::test]
async fn add_from_self_reference_is_rejected() {
    let src = "\
FROM debian:bookworm AS builder
ADD --from=builder /work/output /usr/local/bin/app
";
    let ast = parse(src).expect("parse");
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    let err = build(
        &layout,
        std::path::Path::new("."),
        &ast,
        "example.invalid/x:1",
        &EngineBuildOptions::default(),
    )
    .await
    .unwrap_err();
    match err {
        EngineBuildError::AddFromSelf { stage } => {
            assert_eq!(stage, "builder");
        }
        other => panic!("expected AddFromSelf, got {other:?}"),
    }
}

#[tokio::test]
async fn from_scratch_builds_an_image_from_nothing() {
    // The classic static-appliance shape: an empty base, files ADDed in,
    // metadata on top. No base image is pulled, no container is entered
    // (ADD synthesizes its upper directly), so this runs unprivileged.
    let context = TempDir::new().unwrap();
    std::fs::write(context.path().join("hello.txt"), b"hi from scratch\n").unwrap();

    let src = "FROM scratch\nADD hello.txt /hello.txt\nLABEL org.example.k=v\nENTRYPOINT [\"/hello.txt\"]\n";
    let ast = parse(src).expect("parse");
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    let entry = build_single_stage(
        &layout,
        context.path(),
        &ast,
        "example.invalid/scratch-app:1",
        &EngineBuildOptions::default(),
    )
    .await
    .expect("FROM scratch build succeeds");

    // One layer: the ADD. Config carries the label + entrypoint and the
    // container umf type.
    let manifest: oci_client::manifest::OciImageManifest =
        serde_json::from_slice(&layout.read_blob(&entry.digest).unwrap()).unwrap();
    assert_eq!(manifest.layers.len(), 1, "exactly the ADD layer");
    let config: serde_json::Value =
        serde_json::from_slice(&layout.read_blob(&manifest.config.digest).unwrap()).unwrap();
    assert_eq!(
        config
            .pointer("/config/Labels/org.example.k")
            .and_then(|v| v.as_str()),
        Some("v"),
    );
    assert_eq!(
        config
            .pointer("/config/Labels/org.imagilux.umf.type")
            .and_then(|v| v.as_str()),
        Some("container"),
    );
    assert_eq!(
        config
            .pointer("/config/Entrypoint/0")
            .and_then(|v| v.as_str()),
        Some("/hello.txt"),
    );
    assert_eq!(
        config
            .pointer("/rootfs/diff_ids")
            .and_then(|v| v.as_array())
            .map(Vec::len),
        Some(1),
    );
}

#[tokio::test]
async fn add_oci_image_lays_rootfs_contents_at_destination() {
    use umf_engine::bundle::{Bundle, BundleOptions};
    use umf_oci::image::{ImageConfig, LayerSource, emit_image};

    // Seed the layout with a tiny "userland" image under its canonical
    // ref, so the stage pre-pull short-circuits to the cache — the whole
    // test runs network-free and unprivileged.
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    let base_src = TempDir::new().unwrap();
    std::fs::create_dir_all(base_src.path().join("etc")).unwrap();
    std::fs::create_dir_all(base_src.path().join("usr/bin")).unwrap();
    std::fs::write(base_src.path().join("etc/os-release"), b"NAME=tiny\n").unwrap();
    std::fs::write(base_src.path().join("usr/bin/tool"), b"#!/bin/sh\n").unwrap();
    let layer = LayerSource::from_directory(base_src.path()).unwrap();
    emit_image(
        &layout,
        std::slice::from_ref(&layer),
        &ImageConfig::default(),
        "example.invalid/userland:1",
    )
    .expect("emit seed image");

    // `ADD <oci-ref> /` lays the image's rootfs *contents* on the root
    // tree; `ADD <oci-ref> /opt/base` nests them under the directory.
    let src = "FROM scratch\n\
               ADD example.invalid/userland:1 /\n\
               ADD example.invalid/userland:1 /opt/base\n\
               LABEL org.example.k=v\n";
    let ast = parse(src).expect("parse");
    let context = TempDir::new().unwrap();
    let entry = build_single_stage(
        &layout,
        context.path(),
        &ast,
        "example.invalid/composed:1",
        &EngineBuildOptions::default(),
    )
    .await
    .expect("ADD <oci-ref> container build succeeds");

    // Two ADD layers on a scratch base.
    let manifest: oci_client::manifest::OciImageManifest =
        serde_json::from_slice(&layout.read_blob(&entry.digest).unwrap()).unwrap();
    assert_eq!(manifest.layers.len(), 2, "one layer per ADD");

    // Materialise the built image and assert both placements: contents at
    // `/` (not nested under a `rootfs/` leaf) and contents under the
    // explicit directory.
    let built = Bundle::from_image(
        &layout,
        "example.invalid/composed:1",
        &BundleOptions::default(),
    )
    .expect("bundle the built image");
    assert!(built.rootfs().join("etc/os-release").is_file());
    assert!(built.rootfs().join("usr/bin/tool").is_file());
    assert!(
        !built.rootfs().join("rootfs").exists(),
        "no rootfs/ nesting"
    );
    assert!(built.rootfs().join("opt/base/etc/os-release").is_file());
    assert_eq!(
        std::fs::read(built.rootfs().join("etc/os-release")).unwrap(),
        b"NAME=tiny\n",
    );
}

#[tokio::test]
async fn add_oci_image_with_traversal_destination_is_rejected() {
    let layout_dir = TempDir::new().unwrap();
    let layout = ImageLayout::init(layout_dir.path()).unwrap();
    // Seed so the pre-pull succeeds and the directive handler is reached.
    umf_oci::image::emit_image(
        &layout,
        &[],
        &umf_oci::image::ImageConfig::default(),
        "example.invalid/userland:1",
    )
    .expect("emit seed image");

    let src = "FROM scratch\nADD example.invalid/userland:1 /opt/../../escape\n";
    let ast = parse(src).expect("parse");
    let context = TempDir::new().unwrap();
    let err = build_single_stage(
        &layout,
        context.path(),
        &ast,
        "example.invalid/x:1",
        &EngineBuildOptions::default(),
    )
    .await
    .expect_err("traversal destination must be rejected");
    assert!(
        format!("{err}").contains("destination"),
        "expected a traversal rejection, got {err:?}",
    );
}
