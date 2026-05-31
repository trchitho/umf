//! Unit tests for the `vm_runner` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;

#[test]
fn short_command_truncates_long_lines() {
    let long = "a".repeat(200);
    let s = short_command(&long);
    assert!(s.ends_with("..."));
    assert!(s.chars().count() < 80);
}

#[test]
fn short_command_is_char_safe_at_the_boundary() {
    // 63 ASCII + a multi-byte char straddling byte 64: the old byte-slice
    // `&oneline[..64]` panicked here.
    let cmd = format!("{}€-tail-padding-to-exceed-the-limit", "b".repeat(63));
    let s = short_command(&cmd);
    assert!(s.ends_with("..."));
    assert!(s.chars().count() <= 67);
}

#[tokio::test]
async fn qemu_missing_path_fails_fast() {
    let staging = BuildStaging::new().expect("staging");
    let kernel = KernelLayout {
        release: "6.6.79".into(),
        vmlinuz: staging.path().join("boot/vmlinuz-6.6.79"),
        modules: staging.path().join("lib/modules/6.6.79"),
    };
    let config = RunStepConfig::new(PathBuf::from("/does/not/exist/qemu"), false, "true".into());
    let err = run_step_vm(&staging, &kernel, &config).await.unwrap_err();
    assert!(matches!(err, RunStepError::QemuMissing));
}
