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
        .stdout(contains("inspect"))
        .stdout(contains("doctor"));
}

#[test]
fn doctor_reports_host_state() {
    umf()
        .arg("doctor")
        .assert()
        .success()
        .stdout(contains("Detected runtimes on this host:"))
        .stdout(contains("container runtime:"))
        .stdout(contains("qemu-system-x86_64:"))
        .stdout(contains("/dev/kvm:"));
}

#[test]
fn doctor_with_file_scopes_to_that_build() {
    // The minimal VM fixture (FROM scratch + FIRMWARE + BOOTLOADER) needs
    // nothing on the host — pure-Rust pipeline covers it.
    umf()
        .args(["doctor", fixture("vm_minimal.umf").to_str().unwrap()])
        .assert()
        .success()
        .stdout(contains("This build needs:"))
        .stdout(contains("Status: ready to build."));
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

#[test]
fn build_requires_tag() {
    umf()
        .args(["build", fixture("container.umf").to_str().unwrap()])
        .assert()
        .failure()
        .stderr(contains("--tag"));
}

#[test]
fn build_vm_requires_disk_out() {
    umf()
        .args(["build", fixture("vm_minimal.umf").to_str().unwrap()])
        .assert()
        .failure()
        .stderr(contains("--disk-out"));
}

#[test]
fn build_vm_rejects_push_flag() {
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let efi = scratch.path().join("fake.efi");
    let mut bytes = vec![b'M', b'Z', 0x90, 0x00];
    bytes.extend_from_slice(&[0u8; 252]);
    std::fs::write(&efi, &bytes).expect("seed efi");

    umf()
        .args([
            "build",
            "--disk-out",
            scratch.path().join("vm.img").to_str().unwrap(),
            "--bootloader-path",
            efi.to_str().unwrap(),
            "--push",
            fixture("vm_minimal.umf").to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(contains("--push"));
}

#[test]
fn build_vm_with_kernel_override_succeeds() {
    // Verifies --kernel-path short-circuits the resolver chain, the
    // KERNEL directive is no longer rejected as DirectiveNotWired, and
    // the staging tree carries both rootfs and kernel content after the
    // build.
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let efi = scratch.path().join("fake.efi");
    let mut bytes = vec![b'M', b'Z', 0x90, 0x00];
    bytes.extend_from_slice(&[0u8; 252]);
    std::fs::write(&efi, &bytes).expect("seed efi");

    // Synthetic rootfs tarball (etc/os-release only).
    let mut rootfs_tar = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut rootfs_tar);
        builder.mode(tar::HeaderMode::Deterministic);
        let payload = b"NAME=\"Alpine Linux\"\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "etc/os-release", &payload[..])
            .expect("append");
        builder.finish().expect("finish");
    }
    let rootfs_path = scratch.path().join("rootfs.tar");
    std::fs::write(&rootfs_path, &rootfs_tar).expect("seed rootfs");

    // Synthetic kernel tarball: boot/vmlinuz-6.6.79 + lib/modules/6.6.79/.
    let release = "6.6.79";
    let mut kernel_tar = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut kernel_tar);
        builder.mode(tar::HeaderMode::Deterministic);

        let vmlinuz = b"fake-kernel";
        let mut header = tar::Header::new_gnu();
        header.set_size(vmlinuz.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, format!("boot/vmlinuz-{release}"), &vmlinuz[..])
            .expect("append vmlinuz");

        let module = b"fake-mod";
        let mut header = tar::Header::new_gnu();
        header.set_size(module.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(
                &mut header,
                format!("lib/modules/{release}/kernel/fs/ext4.ko"),
                &module[..],
            )
            .expect("append module");
        builder.finish().expect("finish");
    }
    let kernel_path = scratch.path().join("kernel.tar");
    std::fs::write(&kernel_path, &kernel_tar).expect("seed kernel");

    let disk_out = scratch.path().join("vm.img");
    let layout_dir = scratch.path().join("layout");
    let staging_keep = scratch.path().join("staging");

    umf()
        .args([
            "build",
            "--disk-out",
            disk_out.to_str().unwrap(),
            "--bootloader-path",
            efi.to_str().unwrap(),
            "--rootfs-tarball",
            rootfs_path.to_str().unwrap(),
            "--kernel-path",
            kernel_path.to_str().unwrap(),
            "--staging-keep",
            staging_keep.to_str().unwrap(),
            "--layout-dir",
            layout_dir.to_str().unwrap(),
            fixture("vm_with_kernel.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(contains("kernel: Override"))
        .stdout(contains("release 6.6.79"));

    // Staging carries rootfs + kernel files layered.
    assert!(staging_keep.join("etc/os-release").is_file());
    assert!(
        staging_keep.join("boot/vmlinuz-6.6.79").is_file(),
        "missing vmlinuz in staging",
    );
    assert!(
        staging_keep
            .join("lib/modules/6.6.79/kernel/fs/ext4.ko")
            .is_file(),
        "missing kernel module in staging",
    );
}

#[test]
fn build_vm_with_rootfs_override_succeeds() {
    // Verifies the --rootfs-tarball flag short-circuits the resolver chain,
    // the ROOTFS directive is no longer rejected as `DirectiveNotWired`,
    // and the staging tree is persisted when --staging-keep is set.
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let efi = scratch.path().join("fake.efi");
    let mut bytes = vec![b'M', b'Z', 0x90, 0x00];
    bytes.extend_from_slice(&[0u8; 252]);
    std::fs::write(&efi, &bytes).expect("seed efi");

    // Synthetic rootfs tarball (just /etc/os-release).
    let mut tar_bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut tar_bytes);
        builder.mode(tar::HeaderMode::Deterministic);
        let payload = b"NAME=\"Alpine Linux\"\n";
        let mut header = tar::Header::new_gnu();
        header.set_size(payload.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "etc/os-release", &payload[..])
            .expect("append");
        builder.finish().expect("finish");
    }
    let rootfs_tar = scratch.path().join("rootfs.tar");
    std::fs::write(&rootfs_tar, &tar_bytes).expect("seed tarball");

    let disk_out = scratch.path().join("vm.img");
    let layout_dir = scratch.path().join("layout");
    let staging_keep = scratch.path().join("staging");

    umf()
        .args([
            "build",
            "--disk-out",
            disk_out.to_str().unwrap(),
            "--bootloader-path",
            efi.to_str().unwrap(),
            "--rootfs-tarball",
            rootfs_tar.to_str().unwrap(),
            "--staging-keep",
            staging_keep.to_str().unwrap(),
            "--layout-dir",
            layout_dir.to_str().unwrap(),
            fixture("vm_with_rootfs.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(contains("rootfs: Override"))
        .stdout(contains("staging:"));

    assert!(
        staging_keep.join("etc/os-release").is_file(),
        "staging /etc/os-release missing after build",
    );
}

#[test]
fn build_vm_produces_a_disk_image() {
    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let efi = scratch.path().join("fake.efi");
    let mut bytes = vec![b'M', b'Z', 0x90, 0x00];
    bytes.extend_from_slice(&[0u8; 252]);
    std::fs::write(&efi, &bytes).expect("seed efi");

    let disk_out = scratch.path().join("vm.img");
    let layout_dir = scratch.path().join("layout");

    umf()
        .args([
            "build",
            "--disk-out",
            disk_out.to_str().unwrap(),
            "--bootloader-path",
            efi.to_str().unwrap(),
            "--layout-dir",
            layout_dir.to_str().unwrap(),
            fixture("vm_minimal.umf").to_str().unwrap(),
        ])
        .assert()
        .success()
        .stdout(contains("Built VM disk"))
        .stdout(contains("firmware: Uefi"))
        .stdout(contains("bootloader: SystemdBoot"));

    let disk = std::fs::read(&disk_out).expect("read disk");
    // Protective MBR signature at LBA 0 (0x55, 0xAA at offset 510-511).
    assert_eq!(&disk[510..512], &[0x55, 0xAA], "protective MBR missing");
    // GPT header at LBA 1.
    assert_eq!(&disk[512..520], b"EFI PART", "GPT signature missing");
}

#[test]
fn build_rejects_unknown_secret_key() {
    // Even before docker runs, secret-spec parsing should fail clearly.
    umf()
        .args([
            "build",
            "--tag",
            "example.invalid/test:latest",
            "--secret",
            "id=k,bogus=foo",
            fixture("container.umf").to_str().unwrap(),
        ])
        .assert()
        .failure()
        .stderr(contains("unknown key"));
}

// Docker-gated end-to-end. Spawns `umf build`, verifies the layout was
// populated with the requested ref. Skipped (rather than ignored) when the
// host lacks docker or can't pull alpine:3.21, so CI without docker stays
// green.
#[test]
fn build_end_to_end_lands_image_in_layout() {
    use std::process::{Command as SysCommand, Stdio};
    let docker_ok = SysCommand::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !docker_ok {
        eprintln!("skipping: docker unavailable");
        return;
    }
    let pulled = SysCommand::new("docker")
        .args(["pull", "alpine:3.21"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !pulled {
        eprintln!("skipping: could not pull alpine:3.21");
        return;
    }

    let scratch = tempfile::tempdir().expect("scratch tempdir");
    let source = scratch.path().join("hi.umf");
    std::fs::write(
        &source,
        "FROM alpine:3.21\nRUN echo hello > /tmp/hi\nLABEL umf.cli.test=\"end-to-end\"\n",
    )
    .expect("write umf source");
    let layout_dir = scratch.path().join("layout");

    let ref_name = format!("example.invalid/umf-cli-test:{}", std::process::id());
    let output = umf()
        .args([
            "build",
            "--tag",
            &ref_name,
            "--layout-dir",
            layout_dir.to_str().unwrap(),
            source.to_str().unwrap(),
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("stdout utf-8");
    assert!(
        stdout.contains(&format!("Built {ref_name}")),
        "stdout missing build summary: {stdout}",
    );

    let index_path = layout_dir.join("index.json");
    assert!(index_path.is_file(), "index.json should exist");
    let index: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&index_path).expect("read index")).expect("parse");
    let manifests = index
        .get("manifests")
        .and_then(|v| v.as_array())
        .expect("manifests array");
    let found = manifests.iter().any(|entry| {
        entry
            .get("annotations")
            .and_then(|a| a.get("org.opencontainers.image.ref.name"))
            .and_then(|v| v.as_str())
            == Some(&ref_name)
    });
    assert!(found, "ref {ref_name} not registered in index.json");

    // Cleanup: remove the runtime tag so docker doesn't accumulate
    // `example.invalid/umf-cli-test:*` tags across test runs.
    let _ = SysCommand::new("docker")
        .args(["rmi", "-f", &ref_name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
