//! End-to-end CLI integration tests for the `umf` binary.
//!
//! These spawn the actual built binary via `assert_cmd`, exercise the
//! `parse` subcommand against fixture `.umf` files under `tests/fixtures/`,
//! and snapshot the JSON AST output via `insta`.
//!
//! **Updating snapshots** — when an intentional output change lands, run
//! `cargo insta review` (or `INSTA_UPDATE=always cargo test --test cli`)
//! to accept the new snapshots; review the resulting `.snap.new` files
//! before committing.
//!
//! Snapshots live in `tests/snapshots/`. JSON is filtered to mask source
//! `span` byte offsets so cosmetic source rewrites don't churn snapshots.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;

use assert_cmd::Command;
use predicates::str::contains;

fn umf() -> Command {
    let mut cmd = Command::cargo_bin("umf").expect("umf binary should exist in cargo's target dir");
    // Suppress ANSI escape codes so substring assertions match raw text.
    cmd.env("NO_COLOR", "1");
    cmd
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

// Fixture files under `tests/fixtures/` are immutable test data — byte
// offsets in the resulting AST stay stable as long as no one edits them, so
// snapshots don't need filtering. If a fixture is intentionally updated, run
// `cargo insta review` to accept the new offsets.

#[test]
fn help_prints_subcommands() {
    umf()
        .arg("--help")
        .assert()
        .success()
        .stdout(contains("parse"))
        .stdout(contains("build"))
        .stdout(contains("inspect"));
}

#[test]
fn parse_minimal_succeeds() {
    umf()
        .args(["parse", fixture("minimal.umf").to_str().unwrap()])
        .assert()
        .success()
        .stdout(contains("Ast"))
        .stdout(contains("Scratch"));
}

#[test]
fn parse_unknown_directive_fails() {
    // ariadne colors each highlighted character individually so the source
    // span chars ("FOOBAR") aren't a contiguous substring — match the
    // diagnostic title (uncolored) instead.
    umf()
        .args([
            "parse",
            fixture("invalid_unknown_directive.umf").to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(contains("expected a directive keyword"));
}

#[test]
fn parse_firmware_on_image_fails_with_diagnostic() {
    umf()
        .args([
            "parse",
            fixture("invalid_firmware_on_image.umf").to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(contains("FIRMWARE requires `FROM scratch`"));
}

#[test]
fn parse_format_json_emits_valid_json() {
    let output = umf()
        .args([
            "parse",
            "--format=json",
            fixture("minimal.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(output).expect("stdout should be UTF-8");
    // Round-trip through serde_json to confirm well-formedness.
    let parsed: serde_json::Value =
        serde_json::from_str(&text).expect("output should be valid JSON");
    assert!(parsed["stages"].is_array(), "expected `stages` array");
}

#[test]
fn parse_minimal_json_snapshot() {
    let output = umf()
        .args([
            "parse",
            "--format=json",
            fixture("minimal.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(output).expect("stdout should be UTF-8");
    insta::assert_snapshot!("minimal_ast", text);
}

#[test]
fn parse_container_json_snapshot() {
    let output = umf()
        .args([
            "parse",
            "--format=json",
            fixture("container.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(output).expect("stdout should be UTF-8");
    insta::assert_snapshot!("container_ast", text);
}

#[test]
fn parse_vm_json_snapshot() {
    let output = umf()
        .args([
            "parse",
            "--format=json",
            fixture("vm.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8(output).expect("stdout should be UTF-8");
    insta::assert_snapshot!("vm_ast", text);
}
