//! Host-side runtime requirements — what tools / kernel features the build
//! host needs for a given AST, plus the corresponding detector.
//!
//! UMF's strategy is to embed everything we can (artifact parsing,
//! OCI-layout management, GPT + FAT + SquashFS + CPIO emission, …) and
//! shell out to a small, well-defined set of runtimes for the bits that
//! genuinely need them:
//!
//! * **Container target** — needs a container runtime (`docker` or
//!   `podman`; both sit on top of `runc` + `containerd`).
//! * **VM target — disk artifacts** — needs nothing beyond the Rust
//!   toolchain. The whole pipeline is in-tree.
//! * **VM target — `RUN` directives** (Round 3 #18) — needs `qemu-system-<arch>`,
//!   ideally with KVM accessible at `/dev/kvm`. Without KVM, QEMU falls
//!   back to TCG (software emulation) — works, but slow enough to be
//!   surprising during a build, so we surface that as a warning.
//!
//! The intent is to surface missing runtimes at `umf build` start, *before*
//! we parse + resolve + stage anything — so the operator gets a "install
//! qemu first" message in seconds, not after a five-minute rootfs pull.

use std::path::PathBuf;

use thiserror::Error;
use tracing::debug;
use umf_core::architecture::Architecture;
use umf_core::ast::{Ast, Directive, Stage};

// ── What the AST needs ──────────────────────────────────────────────────────

/// What runtimes the build will exercise — derived from the AST shape.
///
/// All flags default to `false`; [`compute_requirements`] sets them based
/// on which directives the source uses.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RequiredRuntimes {
    /// Container runtime (`docker` / `podman`). Set when the AST builds
    /// the container target (no `FIRMWARE` directive in any stage).
    pub container_runtime: bool,
    /// QEMU binary. Set when the AST builds the VM target *and* has at
    /// least one `RUN` directive — which needs a micro-VM to execute
    /// against the in-progress disk image.
    pub qemu: bool,
    /// KVM device — `/dev/kvm` accessible. Strict-required by the VM RUN
    /// backend for usable performance; QEMU falls back to TCG software
    /// emulation otherwise but it's slow enough to surface as a warning.
    pub kvm: bool,
}

/// Compute the runtime requirements for `ast`.
///
/// VM intent is signalled by `FIRMWARE` presence in a stage; container
/// intent is the absence of `FIRMWARE`. The check is intentionally
/// conservative — if any stage carries `FIRMWARE` plus a `RUN`, QEMU + KVM
/// are flagged up front.
pub fn compute_requirements(ast: &Ast) -> RequiredRuntimes {
    let mut req = RequiredRuntimes::default();
    for stage in &ast.stages {
        if has_firmware(stage) {
            // VM target. Disk pipeline is pure-Rust; only RUN steps
            // need a runtime.
            if has_run_directive(stage) {
                req.qemu = true;
                req.kvm = true;
            }
        } else {
            req.container_runtime = true;
        }
    }
    req
}

fn has_firmware(stage: &Stage) -> bool {
    stage
        .directives
        .iter()
        .any(|d| matches!(d, Directive::Firmware(_)))
}

fn has_run_directive(stage: &Stage) -> bool {
    stage
        .directives
        .iter()
        .any(|d| matches!(d, Directive::Run(_)))
}

// ── What the host actually has ──────────────────────────────────────────────

/// Snapshot of what the build host provides — the result of running
/// [`verify_requirements`].
#[derive(Debug, Clone)]
pub struct DetectedRuntimes {
    /// Container runtime found on `PATH` (`docker` or `podman`), or
    /// `None` when nothing matched.
    pub container_runtime: Option<DetectedContainerRuntime>,
    /// `qemu-system-x86_64` (or arch-equivalent) on `PATH`.
    pub qemu_path: Option<PathBuf>,
    /// `/dev/kvm` status — whether the device exists and is readable.
    pub kvm_status: KvmStatus,
}

/// Which container runtime we found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedContainerRuntime {
    /// Short name — `"docker"` / `"podman"`. Both shell out the same way.
    pub kind: ContainerRuntimeKind,
    /// Absolute path to the binary.
    pub path: PathBuf,
}

/// Names of the container runtimes we recognise. Both sit on the
/// runc/containerd stack at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerRuntimeKind {
    /// `docker` (Moby).
    Docker,
    /// `podman`.
    Podman,
}

impl ContainerRuntimeKind {
    /// Short name used in human-readable messages.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Podman => "podman",
        }
    }
}

/// State of `/dev/kvm` on the build host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvmStatus {
    /// `/dev/kvm` exists and the current process can open it.
    Accessible,
    /// `/dev/kvm` exists but the current process can't open it (group
    /// membership / permission issue).
    PresentNoPermission,
    /// `/dev/kvm` doesn't exist (no KVM on this kernel / wrong host /
    /// macOS / Windows / WSL without nested virt).
    Absent,
}

impl KvmStatus {
    /// `true` when the kernel can give us hardware-accelerated KVM.
    pub const fn is_accessible(self) -> bool {
        matches!(self, Self::Accessible)
    }
}

// ── Errors ──────────────────────────────────────────────────────────────────

/// One missing runtime, captured for assembly into [`MissingRuntimeError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingRuntime {
    /// No container runtime found.
    ContainerRuntime,
    /// `qemu-system-<arch>` absent. The architecture variant records
    /// which arch the build is targeting so the hint can name the right
    /// binary.
    Qemu(Architecture),
}

impl MissingRuntime {
    /// One-line human-readable installation hint.
    pub fn hint(self) -> String {
        match self {
            Self::ContainerRuntime => {
                "install `docker` (Moby) or `podman` — both expose the runc/containerd \
                 stack the container target needs"
                    .into()
            }
            Self::Qemu(arch) => {
                format!(
                    "install `{}` — required by VM-target `RUN` directives \
                     (the micro-VM backend boots the in-progress disk to execute the command)",
                    arch.qemu_binary_name(),
                )
            }
        }
    }
}

/// One or more required runtimes were missing.
#[derive(Debug, Error)]
#[error(
    "host is missing {} required runtime(s): {missing:?}\n\
     hints:\n{}",
    .missing.len(),
    .missing
        .iter()
        .map(|m| format!("  - {m:?}: {}", m.hint()))
        .collect::<Vec<_>>()
        .join("\n"),
)]
pub struct MissingRuntimeError {
    /// The runtimes that were absent.
    pub missing: Vec<MissingRuntime>,
}

// ── Verifier ────────────────────────────────────────────────────────────────

/// Detect what's installed on the host and confirm it satisfies `req`.
///
/// Returns `Ok(DetectedRuntimes)` when everything required is present. KVM
/// is intentionally *not* fatal — when QEMU is present but KVM isn't, the
/// returned `kvm_status` records the situation and the caller decides
/// whether to warn or fall through to TCG.
pub fn verify_requirements(
    req: &RequiredRuntimes,
) -> Result<DetectedRuntimes, MissingRuntimeError> {
    verify_requirements_for(req, Architecture::host())
}

/// Variant of [`verify_requirements`] that detects the QEMU binary for
/// a specific target architecture rather than the build host's. Use
/// when the AST sets a cross-arch `--platform`.
pub fn verify_requirements_for(
    req: &RequiredRuntimes,
    architecture: Architecture,
) -> Result<DetectedRuntimes, MissingRuntimeError> {
    let detected = detect_all_for(architecture);
    let mut missing: Vec<MissingRuntime> = Vec::new();
    if req.container_runtime && detected.container_runtime.is_none() {
        missing.push(MissingRuntime::ContainerRuntime);
    }
    if req.qemu && detected.qemu_path.is_none() {
        missing.push(MissingRuntime::Qemu(architecture));
    }
    if missing.is_empty() {
        Ok(detected)
    } else {
        Err(MissingRuntimeError { missing })
    }
}

/// Detect every known runtime, regardless of what `RequiredRuntimes`
/// asked for. Useful for `umf doctor` and CLI introspection — the full
/// snapshot regardless of what a specific build needs.
///
/// Shorthand for [`detect_all_for`] with [`Architecture::host`] — i.e.
/// detection probes the QEMU binary matching the build host's CPU.
pub fn detect_all() -> DetectedRuntimes {
    detect_all_for(Architecture::host())
}

/// Detect every known runtime, looking up the QEMU binary appropriate
/// for `architecture` (so a host building `linux/arm64` VMs detects
/// `qemu-system-aarch64` rather than `qemu-system-x86_64`).
pub fn detect_all_for(architecture: Architecture) -> DetectedRuntimes {
    DetectedRuntimes {
        container_runtime: detect_container_runtime(),
        qemu_path: which_on_path(architecture.qemu_binary_name()),
        kvm_status: probe_kvm(),
    }
}

fn detect_container_runtime() -> Option<DetectedContainerRuntime> {
    for (kind, name) in [
        (ContainerRuntimeKind::Docker, "docker"),
        (ContainerRuntimeKind::Podman, "podman"),
    ] {
        if let Some(path) = which_on_path(name) {
            debug!(
                runtime = name,
                ?path,
                "host_requirements: found container runtime"
            );
            return Some(DetectedContainerRuntime { kind, path });
        }
    }
    None
}

fn probe_kvm() -> KvmStatus {
    let path = std::path::Path::new("/dev/kvm");
    if !path.exists() {
        return KvmStatus::Absent;
    }
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        Ok(_) => KvmStatus::Accessible,
        Err(_) => KvmStatus::PresentNoPermission,
    }
}

fn which_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use umf_parser::parse;

    #[test]
    fn container_build_requires_container_runtime() {
        let ast = parse("FROM debian:bookworm\nRUN echo hi\n").expect("parse");
        let req = compute_requirements(&ast);
        assert!(req.container_runtime);
        assert!(!req.qemu);
        assert!(!req.kvm);
    }

    #[test]
    fn vm_build_with_no_run_needs_no_runtime() {
        let ast = parse("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nBOOTLOADER systemd-boot\n")
            .expect("parse");
        let req = compute_requirements(&ast);
        assert!(!req.container_runtime);
        assert!(!req.qemu);
        assert!(!req.kvm);
    }

    #[test]
    fn vm_build_with_run_needs_qemu_and_kvm() {
        let ast = parse(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS alpine:3.21.0\n\
             ENTRYPOINT systemd\n\
             RUN apk add curl\n",
        )
        .expect("parse");
        let req = compute_requirements(&ast);
        assert!(!req.container_runtime);
        assert!(req.qemu);
        assert!(req.kvm);
    }

    #[test]
    fn multistage_container_build_only_needs_container_runtime() {
        let ast = parse(
            "\
FROM debian:bookworm AS builder
RUN make

FROM debian:bookworm-slim
ADD --from=builder /work/output /usr/local/bin/output
",
        )
        .expect("parse");
        let req = compute_requirements(&ast);
        assert!(req.container_runtime);
        assert!(!req.qemu);
    }

    /// Even when nothing is required, `verify_requirements` still
    /// reports what the host has — that's what `umf doctor` reads.
    #[test]
    fn empty_requirements_yields_ok_with_detected_snapshot() {
        let req = RequiredRuntimes::default();
        let detected = verify_requirements(&req).expect("ok");
        // Detected is whatever the host carries — we just confirm the
        // call shape works.
        let _ = detected.container_runtime;
        let _ = detected.qemu_path;
        let _ = detected.kvm_status;
    }

    /// Asking for a runtime that isn't present produces an error whose
    /// `Display` names the missing runtime + a per-architecture hint.
    #[test]
    fn missing_runtime_error_displays_helpfully() {
        let err = MissingRuntimeError {
            missing: vec![MissingRuntime::Qemu(Architecture::X86_64)],
        };
        let rendered = format!("{err}");
        assert!(rendered.contains("Qemu"));
        assert!(rendered.contains("install `qemu-system-x86_64`"));
    }

    #[test]
    fn missing_qemu_hint_adapts_to_target_architecture() {
        let err = MissingRuntimeError {
            missing: vec![MissingRuntime::Qemu(Architecture::Aarch64)],
        };
        let rendered = format!("{err}");
        assert!(rendered.contains("install `qemu-system-aarch64`"));
    }
}
