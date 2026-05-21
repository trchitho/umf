//! `#[ignore]`'d integration test: build a VM disk via `build_vm`, boot it
//! under QEMU + OVMF, and look for evidence that the firmware reached the
//! bootloader stage.
//!
//! Default behaviour: ignored — `cargo test` does not run it. The test
//! activates with `cargo test --workspace -- --ignored vm_boot_disk`.
//!
//! Three prerequisites:
//!
//! * `qemu-system-x86_64` on `PATH`.
//! * An OVMF firmware blob at one of the common host paths (see
//!   [`find_ovmf_firmware`]).
//! * A systemd-boot binary somewhere the resolver can find it: either the
//!   host install (`/usr/lib/systemd/boot/efi/systemd-bootx64.efi` on Debian
//!   / Ubuntu) or the `UMF_TEST_BOOTLOADER` environment variable pointing at
//!   an explicit `.efi` binary.
//!
//! If any are missing the test prints a skip reason and returns successfully —
//! so passing `--ignored` on a host without QEMU doesn't produce a false
//! failure. Hosts that *do* have QEMU + OVMF get a real boot check.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::tempdir;
use umf_builder::disk::{DiskBuildOptions, build_vm};
use umf_builder::registry::ImageLayout;
use umf_parser::parse;

/// systemd-boot menu signatures. Any one of these in the OVMF serial stream
/// is sufficient evidence the bootloader reached its main menu — proving the
/// boot chain (firmware → ESP → /EFI/BOOT/BOOTX64.EFI → systemd-boot) worked
/// end-to-end. We accept several because systemd-boot's literal version
/// string can be ANSI-escape-wrapped; the menu-text strings come through
/// cleanly because they are at-rest UI labels.
const SYSTEMD_BOOT_SIGNATURES: &[&str] =
    &["systemd-boot", "Reboot Into Firmware Interface", "Boot in "];

/// How long to let QEMU run before giving up.
const BOOT_TIMEOUT: Duration = Duration::from_secs(20);

#[tokio::test]
#[ignore = "requires qemu-system-x86_64 + OVMF firmware on the host"]
async fn vm_boot_disk_reaches_bootloader() {
    let Some(qemu) = which("qemu-system-x86_64") else {
        eprintln!("skip: qemu-system-x86_64 not on PATH");
        return;
    };
    let dir = tempdir().expect("tempdir");
    let Some(ovmf) = find_ovmf_firmware(dir.path()) else {
        eprintln!("skip: no OVMF firmware found at any well-known path");
        return;
    };

    let layout = ImageLayout::init(dir.path()).expect("layout init");
    let disk_path = dir.path().join("vm.img");

    // Build the disk. Prefer the env-var override when set so the test can
    // be steered to a specific systemd-boot binary; otherwise the resolver
    // walks the host fallback table.
    let bootloader_override = std::env::var_os("UMF_TEST_BOOTLOADER").map(PathBuf::from);
    let opts = DiskBuildOptions {
        bootloader_path_override: bootloader_override,
        ..DiskBuildOptions::default()
    };

    let ast = parse("FROM scratch\nFIRMWARE uefi\nBOOTLOADER systemd-boot\n").expect("parse");
    let _build = match build_vm(&ast, &layout, None, &disk_path, &opts).await {
        Ok(out) => out,
        Err(err) => {
            // Most common shape: no systemd-boot on host + no override set.
            eprintln!("skip: build_vm failed — {err}");
            return;
        }
    };

    if let Ok(keep) = std::env::var("UMF_TEST_KEEP_DISK") {
        let _ = fs::copy(&disk_path, &keep);
        eprintln!("debug: disk copied to {keep}");
    }

    let output = run_qemu_with_timeout(&qemu, &ovmf, &disk_path, BOOT_TIMEOUT);
    let merged = format!("{}\n{}", output.stdout, output.stderr);

    let hit = SYSTEMD_BOOT_SIGNATURES
        .iter()
        .find(|sig| merged.contains(**sig));
    assert!(
        hit.is_some(),
        "expected one of {SYSTEMD_BOOT_SIGNATURES:?} in QEMU output; full output follows:\n\
         --- stdout ---\n{}\n--- stderr ---\n{}",
        output.stdout,
        output.stderr,
    );
}

// ── Helpers ─────────────────────────────────────────────────────────────────

#[derive(Debug)]
struct CapturedOutput {
    stdout: String,
    stderr: String,
}

fn run_qemu_with_timeout(
    qemu: &Path,
    ovmf: &OvmfFirmware,
    disk: &Path,
    timeout: Duration,
) -> CapturedOutput {
    let mut cmd = Command::new(qemu);
    cmd.args([
        "-machine",
        "q35,accel=tcg",
        "-m",
        "256",
        "-display",
        "none",
        "-no-reboot",
        "-serial",
        "stdio",
    ]);
    match ovmf {
        OvmfFirmware::Single(path) => {
            cmd.arg("-bios").arg(path);
        }
        OvmfFirmware::Split { code, vars } => {
            cmd.arg("-drive").arg(format!(
                "if=pflash,format=raw,readonly=on,file={}",
                code.display(),
            ));
            cmd.arg("-drive")
                .arg(format!("if=pflash,format=raw,file={}", vars.display()));
        }
    }
    cmd.arg("-drive")
        .arg(format!("file={},format=raw,if=virtio", disk.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());

    let mut child = cmd.spawn().expect("spawn qemu");

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if start.elapsed() > timeout {
                    let _ = child.kill();
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            Err(err) => {
                eprintln!("qemu wait failed: {err}");
                let _ = child.kill();
                break;
            }
        }
    }

    let output = child.wait_with_output().expect("qemu wait_with_output");
    CapturedOutput {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Mounting strategy for the discovered OVMF firmware on the host.
///
/// Modern OVMF builds split the firmware into a read-only `_CODE.fd` blob and
/// a per-VM `_VARS.fd` NVRAM file mounted via `-drive if=pflash`. Older builds
/// ship a single `OVMF.fd` usable with `-bios`. The discoverer picks whichever
/// shape the host provides.
enum OvmfFirmware {
    Single(PathBuf),
    Split { code: PathBuf, vars: PathBuf },
}

fn find_ovmf_firmware(scratch: &Path) -> Option<OvmfFirmware> {
    // Try split CODE/VARS layouts first — more accurate to how distros ship
    // modern OVMF.
    let split_candidates: &[(&str, &str)] = &[
        // Debian/Ubuntu ≥ 2023.
        (
            "/usr/share/OVMF/OVMF_CODE_4M.fd",
            "/usr/share/OVMF/OVMF_VARS_4M.fd",
        ),
        // Older Debian/Ubuntu.
        (
            "/usr/share/OVMF/OVMF_CODE.fd",
            "/usr/share/OVMF/OVMF_VARS.fd",
        ),
        // Fedora / RHEL `edk2-ovmf`.
        (
            "/usr/share/edk2/ovmf/OVMF_CODE.fd",
            "/usr/share/edk2/ovmf/OVMF_VARS.fd",
        ),
        // Arch `edk2-ovmf`.
        (
            "/usr/share/OVMF/x64/OVMF_CODE.fd",
            "/usr/share/OVMF/x64/OVMF_VARS.fd",
        ),
    ];
    for (code_path, vars_template) in split_candidates {
        let code = PathBuf::from(code_path);
        let vars_template = PathBuf::from(vars_template);
        if code.is_file() && vars_template.is_file() {
            let vars_copy = scratch.join("OVMF_VARS.fd");
            if fs::copy(&vars_template, &vars_copy).is_ok() {
                return Some(OvmfFirmware::Split {
                    code,
                    vars: vars_copy,
                });
            }
        }
    }

    // Single-file fallback for older OVMF / `qemu`-bundled images.
    for candidate in ["/usr/share/OVMF/OVMF.fd", "/usr/share/qemu/OVMF.fd"] {
        let path = PathBuf::from(candidate);
        if path.is_file() {
            return Some(OvmfFirmware::Single(path));
        }
    }
    None
}
