//! VM RUN backend — execute a single `RUN` directive in a micro-VM and
//! capture the result.
//!
//! Round 3, issue #18. The flow per RUN step:
//!
//! 1. Write the command to `<staging>/.umf-cmd` and env to
//!    `<staging>/.umf-env` so the guest reads them via the 9p share.
//! 2. Generate a run-flavour initramfs ([`crate::initrd::InitramfsFlavor::Run`]).
//! 3. Spawn `qemu-system-x86_64` with direct kernel boot
//!    (`-kernel` + `-initrd`) + a 9p mount of the staging dir + a
//!    virtio-net interface for outbound network access. Boot is fast
//!    (~1 s with KVM) because we skip OVMF / GPT / FAT entirely.
//! 4. The guest's init mounts the 9p share, sources `.umf-env`, chroots
//!    into `/sysroot`, exec's the command, writes the exit code to
//!    `<staging>/.umf-run-exit`, powers off.
//! 5. Host reads the exit code, captures the serial output that QEMU
//!    streamed back over stdio, cleans up the helper files.
//!
//! Result: filesystem mutations the RUN performed are already on the host
//! (the 9p share writes through), and the host sees stdout/stderr + exit
//! code without any per-RUN disk-diff machinery. Subsequent RUN steps
//! see the cumulative state.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use thiserror::Error;
use tokio::process::Command;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::initrd::{InitramfsFlavor, InitrdError, generate_initramfs_with_flavor};
use crate::kernel::KernelLayout;
use umf_oci::staging::BuildStaging;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by the VM RUN backend.
#[derive(Debug, Error)]
pub enum RunStepError {
    /// QEMU is required for this RUN step but not on `PATH`. The
    /// host-requirements preflight should catch this earlier; the error
    /// is here in case `run_step_vm` is invoked directly.
    #[error("qemu-system-x86_64 not on PATH — required to execute VM RUN steps")]
    QemuMissing,

    /// QEMU spawned but failed to exit cleanly (segfault / kill / similar).
    #[error("qemu exited abnormally with status {status:?}")]
    QemuAbnormalExit {
        /// Exit status the QEMU process reported.
        status: std::process::ExitStatus,
    },

    /// The guest's init wrote nothing to `<staging>/.umf-run-exit` —
    /// usually a sign the kernel panicked before reaching the chroot, or
    /// the 9p mount couldn't be established.
    #[error(
        "guest init never wrote the exit-code marker — likely a kernel \
         panic or missing 9p / virtio modules in /lib/modules/<release>/"
    )]
    GuestNeverFinished,

    /// `.umf-run-exit` was present but its contents weren't a valid
    /// integer (corrupt / partial write).
    #[error("guest wrote a malformed exit code: {0:?}")]
    MalformedExitCode(String),

    /// Initramfs generation for this RUN step failed.
    #[error("initrd: {0}")]
    Initrd(#[from] InitrdError),

    /// Underlying I/O error (writing helper files, reading exit code, ...).
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),

    /// The RUN's timeout elapsed before the guest powered off. The guest
    /// was killed; staging state may be partial.
    #[error(
        "RUN timed out after {timeout:?} — guest was forcibly stopped, \
         staging may be partially modified"
    )]
    Timeout {
        /// Configured timeout.
        timeout: Duration,
    },
}

// ── Configuration + result ──────────────────────────────────────────────────

/// Input configuration for a single VM RUN step.
#[derive(Debug, Clone)]
pub struct RunStepConfig {
    /// Shell command to execute inside the chroot, via `/bin/sh -c`.
    pub command: String,
    /// Environment variables to set before the command runs. Sourced as
    /// `KEY=VALUE` lines.
    pub env: BTreeMap<String, String>,
    /// Path to the `qemu-system-<arch>` binary. From
    /// [`crate::host_requirements::DetectedRuntimes`].
    pub qemu_path: PathBuf,
    /// Whether `/dev/kvm` is accessible — drives the choice between
    /// `-enable-kvm` (hardware acceleration) and TCG (software emulation,
    /// much slower).
    pub kvm_available: bool,
    /// Guest RAM in MiB. Default 512.
    pub memory_mib: u32,
    /// Guest CPU count. Default 2.
    pub cpus: u32,
    /// Wall-clock timeout for the VM. Default 5 minutes.
    pub timeout: Duration,
}

impl RunStepConfig {
    /// Sensible defaults given a detected QEMU + KVM availability.
    pub fn new(qemu_path: PathBuf, kvm_available: bool, command: String) -> Self {
        Self {
            command,
            env: BTreeMap::new(),
            qemu_path,
            kvm_available,
            memory_mib: 512,
            cpus: 2,
            timeout: Duration::from_secs(5 * 60),
        }
    }
}

/// Result of a successful VM RUN step.
#[derive(Debug, Clone)]
pub struct RunStepResult {
    /// Exit code the guest's command returned (as recorded by the init
    /// script via `$?`). `0` means success.
    pub exit_code: i32,
    /// Combined stdout + stderr captured from the guest's serial console.
    pub serial_output: String,
    /// Wall-clock time from QEMU spawn to QEMU exit.
    pub duration: Duration,
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Execute one RUN step: spin up a micro-VM that chroots into the
/// staging tree, runs `config.command`, and returns the exit code +
/// serial output.
///
/// Filesystem mutations the command makes are already persisted on the
/// host (via the 9p share) by the time this function returns.
pub async fn run_step_vm(
    staging: &BuildStaging,
    kernel: &KernelLayout,
    config: &RunStepConfig,
) -> Result<RunStepResult, RunStepError> {
    if !config.qemu_path.is_file() {
        return Err(RunStepError::QemuMissing);
    }
    info!(
        cmd = %short_command(&config.command),
        kernel = %kernel.release,
        kvm = config.kvm_available,
        "vm_runner: starting RUN step",
    );

    // 1. Stage the helper files so the guest's init can read them.
    let cmd_path = staging.path().join(".umf-cmd");
    let env_path = staging.path().join(".umf-env");
    let exit_path = staging.path().join(".umf-run-exit");
    std::fs::write(&cmd_path, config.command.as_bytes())?;
    if !config.env.is_empty() {
        let body: String = config
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&env_path, body.as_bytes())?;
    }
    // Pre-clear any prior exit marker (re-runs).
    let _ = std::fs::remove_file(&exit_path);

    // 2. Generate the run-flavour initramfs.
    let (initrd_bytes, _report) =
        generate_initramfs_with_flavor(staging, kernel, InitramfsFlavor::Run)?;
    let scratch = tempfile::Builder::new()
        .prefix("umf-run-initrd-")
        .tempdir()?;
    let initrd_path = scratch.path().join("initrd.img");
    std::fs::write(&initrd_path, &initrd_bytes)?;

    // 3. Build the QEMU command line.
    let qemu_args = build_qemu_args(&kernel.vmlinuz, &initrd_path, staging.path(), config);
    debug!(?qemu_args, "vm_runner: qemu command line");

    // 4. Spawn + wait with timeout.
    let started = Instant::now();
    let mut cmd = Command::new(&config.qemu_path);
    cmd.args(&qemu_args);
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.stdin(Stdio::null());

    let child = cmd.spawn()?;
    let output_future = child.wait_with_output();
    let output = match tokio::time::timeout(config.timeout, output_future).await {
        Ok(res) => res?,
        Err(_) => {
            warn!("vm_runner: timeout — killing qemu");
            return Err(RunStepError::Timeout {
                timeout: config.timeout,
            });
        }
    };
    let duration = started.elapsed();

    // 5. Surface QEMU's status — for diagnostics. The build outcome
    // depends on the *guest's* exit code, not QEMU's, so a non-zero
    // QEMU status is itself a fault (panic / OOM / kill).
    if !output.status.success() {
        return Err(RunStepError::QemuAbnormalExit {
            status: output.status,
        });
    }

    // 6. Read the guest's exit code from the staging marker file.
    let exit_code_raw =
        std::fs::read_to_string(&exit_path).map_err(|_| RunStepError::GuestNeverFinished)?;
    let exit_code: i32 = exit_code_raw
        .trim()
        .parse()
        .map_err(|_| RunStepError::MalformedExitCode(exit_code_raw.clone()))?;

    // 7. Clean up helper files so subsequent RUNs / the final squashfs
    // don't see UMF-internal markers.
    let _ = std::fs::remove_file(&cmd_path);
    let _ = std::fs::remove_file(&env_path);
    let _ = std::fs::remove_file(&exit_path);

    let serial_output = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    info!(
        exit_code,
        duration = ?duration,
        "vm_runner: RUN step completed",
    );
    Ok(RunStepResult {
        exit_code,
        serial_output,
        duration,
    })
}

// ── QEMU argument assembly ──────────────────────────────────────────────────

/// Assemble the QEMU command-line arguments for one RUN step.
///
/// Direct kernel boot (no OVMF, no GPT/FAT) so the VM is up in ~1 second
/// with KVM. 9p shares the host staging dir; virtio-net (user-mode
/// networking) gives outbound access without bridge config.
fn build_qemu_args(
    kernel: &Path,
    initrd: &Path,
    staging_dir: &Path,
    config: &RunStepConfig,
) -> Vec<String> {
    let mut args: Vec<String> = Vec::with_capacity(24);

    args.push("-machine".into());
    args.push(if config.kvm_available {
        "q35,accel=kvm".into()
    } else {
        "q35,accel=tcg".into()
    });
    if config.kvm_available {
        args.push("-enable-kvm".into());
        args.push("-cpu".into());
        args.push("host".into());
    } else {
        args.push("-cpu".into());
        args.push("max".into());
    }
    args.push("-m".into());
    args.push(format!("{}", config.memory_mib));
    args.push("-smp".into());
    args.push(format!("{}", config.cpus));
    args.push("-no-reboot".into());
    args.push("-display".into());
    args.push("none".into());
    args.push("-serial".into());
    args.push("stdio".into());

    args.push("-kernel".into());
    args.push(kernel.display().to_string());
    args.push("-initrd".into());
    args.push(initrd.display().to_string());
    args.push("-append".into());
    args.push("console=ttyS0 quiet panic=1".into());

    // 9p share for the staging dir.
    args.push("-virtfs".into());
    args.push(format!(
        "local,path={},mount_tag={},security_model=mapped-xattr,id=stage",
        staging_dir.display(),
        crate::disk::MOUNT_TAG_STAGING,
    ));

    // User-mode networking — no bridge or root needed, the guest gets
    // outbound NAT.
    args.push("-netdev".into());
    args.push("user,id=net0".into());
    args.push("-device".into());
    args.push("virtio-net-pci,netdev=net0".into());

    args
}

fn short_command(cmd: &str) -> String {
    let oneline = cmd.replace('\n', " ").trim().to_string();
    if oneline.len() > 64 {
        format!("{}...", &oneline[..64])
    } else {
        oneline
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn qemu_args_use_kvm_when_available() {
        let config = RunStepConfig::new(
            PathBuf::from("/usr/bin/qemu-system-x86_64"),
            true,
            "true".into(),
        );
        let args = build_qemu_args(
            Path::new("/tmp/vmlinuz"),
            Path::new("/tmp/initrd.img"),
            Path::new("/tmp/staging"),
            &config,
        );
        let joined = args.join(" ");
        assert!(joined.contains("accel=kvm"), "missing kvm accel: {joined}");
        assert!(joined.contains("-enable-kvm"));
        assert!(joined.contains("-cpu host"));
    }

    #[test]
    fn qemu_args_fall_back_to_tcg_without_kvm() {
        let config = RunStepConfig::new(
            PathBuf::from("/usr/bin/qemu-system-x86_64"),
            false,
            "true".into(),
        );
        let args = build_qemu_args(
            Path::new("/tmp/vmlinuz"),
            Path::new("/tmp/initrd.img"),
            Path::new("/tmp/staging"),
            &config,
        );
        let joined = args.join(" ");
        assert!(
            joined.contains("accel=tcg"),
            "expected tcg fallback: {joined}"
        );
        assert!(!joined.contains("-enable-kvm"));
    }

    #[test]
    fn qemu_args_mount_staging_as_9p_share() {
        let config = RunStepConfig::new(
            PathBuf::from("/usr/bin/qemu-system-x86_64"),
            true,
            "true".into(),
        );
        let args = build_qemu_args(
            Path::new("/tmp/vmlinuz"),
            Path::new("/tmp/initrd.img"),
            Path::new("/var/staging"),
            &config,
        );
        let joined = args.join(" ");
        assert!(joined.contains("mount_tag=umfstage"));
        assert!(joined.contains("path=/var/staging"));
        assert!(joined.contains("security_model=mapped-xattr"));
    }

    #[test]
    fn qemu_args_attach_virtio_net_for_outbound() {
        let config = RunStepConfig::new(
            PathBuf::from("/usr/bin/qemu-system-x86_64"),
            true,
            "true".into(),
        );
        let args = build_qemu_args(
            Path::new("/tmp/vmlinuz"),
            Path::new("/tmp/initrd.img"),
            Path::new("/tmp/staging"),
            &config,
        );
        let joined = args.join(" ");
        assert!(joined.contains("user,id=net0"));
        assert!(joined.contains("virtio-net-pci,netdev=net0"));
    }

    #[test]
    fn short_command_truncates_long_lines() {
        let long = "a".repeat(200);
        let s = short_command(&long);
        assert!(s.ends_with("..."));
        assert!(s.len() < 80);
    }

    #[tokio::test]
    async fn qemu_missing_path_fails_fast() {
        let staging = BuildStaging::new().expect("staging");
        let kernel = KernelLayout {
            release: "6.6.79".into(),
            vmlinuz: staging.path().join("boot/vmlinuz-6.6.79"),
            modules: staging.path().join("lib/modules/6.6.79"),
        };
        let config =
            RunStepConfig::new(PathBuf::from("/does/not/exist/qemu"), false, "true".into());
        let err = run_step_vm(&staging, &kernel, &config).await.unwrap_err();
        assert!(matches!(err, RunStepError::QemuMissing));
    }
}
