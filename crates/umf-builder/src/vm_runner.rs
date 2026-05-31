//! VM RUN backend — execute a single `RUN` directive in a micro-VM and
//! capture the result.
//!
//! Round 3, issue #18. The flow per RUN step:
//!
//! 1. Write the command to `<staging>/.umf-cmd` and env to
//!    `<staging>/.umf-env` so the guest reads them via the 9p share.
//! 2. Generate a run-flavour initramfs ([`crate::initrd::InitramfsFlavor::Run`]).
//! 3. Hand a [`umf_vmm::VmSpec`] (direct kernel boot + a 9p share of the
//!    staging dir + serial captured to a file) to the [`umf_vmm`] QEMU
//!    backend. Boot is fast (~1 s with KVM) because we skip OVMF / GPT /
//!    FAT entirely.
//! 4. The guest's init mounts the 9p share, sources `.umf-env`, chroots
//!    into `/sysroot`, exec's the command, writes the exit code to
//!    `<staging>/.umf-run-exit`, powers off.
//! 5. The host reads the exit code, reads the captured serial output,
//!    cleans up the helper files.
//!
//! Result: filesystem mutations the RUN performed are already on the host
//! (the 9p share writes through), and the host sees stdout/stderr + exit
//! code without any per-RUN disk-diff machinery. Subsequent RUN steps
//! see the cumulative state.
//!
//! The actual `qemu-system-*` spawn lives in [`umf_vmm`]'s QEMU backend —
//! this module owns only the build-specific lifecycle (helper files,
//! initramfs, exit-code marker) around it.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use thiserror::Error;
use tokio::time::Instant;
use tracing::{info, warn};

use umf_vmm::backends::qemu::QemuRuntime;
use umf_vmm::{
    BootSource, ControlMode, DisplayMode, NinePShare, SerialMode, VmArch, VmRuntime, VmSpec,
};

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

    /// QEMU spawned but exited with a non-zero / signalled status. The
    /// guest powers off cleanly (`-no-reboot` ⇒ qemu exits 0), so a bad
    /// *QEMU* status means the VM itself faulted (panic / OOM / kill); the
    /// guest's own exit code lives in the staging marker file.
    #[error("qemu exited abnormally (status code {code:?})")]
    QemuAbnormalExit {
        /// QEMU's process exit code, or `None` if it was killed by a signal.
        code: Option<i32>,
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

    /// The umf-vmm layer failed to spawn or wait on the micro-VM.
    #[error("vmm: {0}")]
    Vmm(#[from] umf_vmm::VmError),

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
    /// hardware acceleration (`-enable-kvm`) and TCG (software emulation,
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

    // 3. Build the micro-VM spec: direct-kernel boot, the staging tree
    //    shared in over 9p, serial captured to a file, no control channel
    //    (the guest powers itself off when the command finishes).
    let serial_path = scratch.path().join("serial.log");
    let spec = VmSpec {
        // The qemu binary path already encodes the target arch (the host
        // preflight resolved `qemu-system-<arch>` for the build's
        // platform); derive the machine type from it so an aarch64 build's
        // micro-VM gets `-machine virt` rather than x86 `q35`.
        arch: arch_from_qemu_path(&config.qemu_path),
        boot: BootSource::DirectKernel {
            kernel: kernel.vmlinuz.clone(),
            initrd: initrd_path.clone(),
            cmdline: "console=ttyS0 quiet panic=1".to_string(),
        },
        memory_mib: config.memory_mib,
        cpus: config.cpus,
        kvm: config.kvm_available,
        display: DisplayMode::None,
        port_forwards: Vec::new(),
        control: ControlMode::None,
        shares: vec![NinePShare {
            host_path: staging.path().to_path_buf(),
            mount_tag: crate::disk::MOUNT_TAG_STAGING.to_string(),
        }],
        serial: SerialMode::File(serial_path.clone()),
    };

    // 4. Spawn through umf-vmm and wait for the guest to power off,
    //    bounded by the configured timeout. On timeout the handle drops
    //    and umf-vmm's `kill_on_drop` terminates qemu — no orphan.
    let runtime = QemuRuntime::with_binary(config.qemu_path.to_string_lossy().into_owned());
    let started = Instant::now();
    let mut handle = runtime.create(&spec).await?;
    let exit = match tokio::time::timeout(config.timeout, runtime.wait(&mut handle)).await {
        Ok(res) => res?,
        Err(_) => {
            warn!("vm_runner: timeout — qemu killed via kill_on_drop");
            return Err(RunStepError::Timeout {
                timeout: config.timeout,
            });
        }
    };
    let duration = started.elapsed();

    // 5. QEMU's own status is a fault signal: the guest powers off cleanly
    //    (`-no-reboot` ⇒ qemu exits 0), so a non-zero / signalled qemu
    //    means the VM itself faulted (panic / OOM / kill).
    if exit != Some(0) {
        return Err(RunStepError::QemuAbnormalExit { code: exit });
    }

    // 6. Read the guest's exit code from the staging marker file.
    let exit_code_raw =
        std::fs::read_to_string(&exit_path).map_err(|_| RunStepError::GuestNeverFinished)?;
    let exit_code: i32 = exit_code_raw
        .trim()
        .parse()
        .map_err(|_| RunStepError::MalformedExitCode(exit_code_raw.clone()))?;

    // 7. Clean up helper files so subsequent RUNs / the final squashfs
    //    don't see UMF-internal markers.
    let _ = std::fs::remove_file(&cmd_path);
    let _ = std::fs::remove_file(&env_path);
    let _ = std::fs::remove_file(&exit_path);

    // 8. The guest console was captured to the serial file.
    let serial_output = std::fs::read_to_string(&serial_path).unwrap_or_default();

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

/// Infer the guest [`VmArch`] from the resolved `qemu-system-<arch>`
/// binary path. The host preflight already picked the binary matching the
/// build's target platform, so its filename is the authoritative arch
/// signal here. Defaults to [`VmArch::host`] when the name carries no
/// recognised arch token (e.g. a wrapper script) — the same loud-default
/// posture the rest of the codebase takes.
fn arch_from_qemu_path(qemu_path: &std::path::Path) -> VmArch {
    let name = qemu_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.contains("aarch64") || name.contains("arm64") {
        VmArch::Aarch64
    } else if name.contains("x86_64") || name.contains("amd64") {
        VmArch::X86_64
    } else {
        VmArch::host()
    }
}

fn short_command(cmd: &str) -> String {
    let oneline = cmd.replace('\n', " ").trim().to_string();
    if oneline.chars().count() > 64 {
        // Cut on a char boundary: the old `&oneline[..64]` byte-slice panicked
        // when a RUN command had a multi-byte char straddling byte 64.
        let head: String = oneline.chars().take(64).collect();
        format!("{head}...")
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
        let config =
            RunStepConfig::new(PathBuf::from("/does/not/exist/qemu"), false, "true".into());
        let err = run_step_vm(&staging, &kernel, &config).await.unwrap_err();
        assert!(matches!(err, RunStepError::QemuMissing));
    }
}
