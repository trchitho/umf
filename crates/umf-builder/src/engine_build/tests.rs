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
async fn from_scratch_is_rejected() {
    let src = "FROM scratch\nLABEL k=v\n";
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
        matches!(err, EngineBuildError::FromScratchNotSupported),
        "expected FromScratchNotSupported, got {err:?}",
    );
}
