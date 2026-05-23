//! Youki-`libcontainer`-backed [`ContainerRuntime`].
//!
//! Wraps an OCI bundle in a kernel overlayfs (so RUN-step writes land in
//! a captured upper-dir), points `libcontainer`'s `ContainerBuilder` at
//! the bundle, runs the container to completion, and returns the
//! captured upper-dir to the caller.
//!
//! ## Privilege model in this revision
//!
//! Kernel overlayfs needs `CAP_SYS_ADMIN`, so this backend currently
//! requires root or an explicitly-capability-bearing umf binary on the
//! host. Rootless support (fuse-overlayfs or a host-side user-namespace
//! wrapper) is a follow-up — the bundle spec we produce is already
//! rootless-shaped, the gap is purely about how the overlay gets
//! mounted.

use std::path::PathBuf;

use libcontainer::container::builder::ContainerBuilder;
use libcontainer::syscall::syscall::SyscallType;
use nix::sys::wait::{WaitStatus, waitpid};

use crate::backends::noop::apply_run_spec_to_bundle;
use crate::bundle::Bundle;
use crate::error::EngineError;
use crate::overlay::Overlay;
use crate::runtime::{ContainerRuntime, RunOutcome, RunSpec};

/// libcontainer-backed [`ContainerRuntime`].
///
/// Holds the path to libcontainer's per-instance state dir (a tempdir
/// is fine; libcontainer creates per-id subdirs underneath).
#[derive(Debug, Clone)]
pub struct LibcontainerRuntime {
    /// Where libcontainer stores its per-container state files. Each
    /// `RunSpec::id` gets a subdirectory. Equivalent to youki CLI's
    /// `--root` flag (default `/run/youki`).
    state_root: PathBuf,
}

impl LibcontainerRuntime {
    /// Build a runtime that stores libcontainer state under `state_root`.
    /// The directory is created if it does not exist.
    ///
    /// # Errors
    /// Filesystem error if the directory can't be created.
    pub fn new(state_root: impl Into<PathBuf>) -> Result<Self, EngineError> {
        let state_root = state_root.into();
        std::fs::create_dir_all(&state_root)?;
        Ok(Self { state_root })
    }

    /// Convenience constructor that picks a sensible default state
    /// directory: `$XDG_RUNTIME_DIR/umf-engine` if the env var is set,
    /// `/run/umf-engine` otherwise.
    ///
    /// # Errors
    /// Filesystem error if the chosen directory can't be created.
    pub fn with_default_state_root() -> Result<Self, EngineError> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map_or_else(|| PathBuf::from("/run"), PathBuf::from);
        Self::new(base.join("umf-engine"))
    }
}

impl ContainerRuntime for LibcontainerRuntime {
    fn run(&self, bundle: &mut Bundle, spec: &RunSpec) -> Result<RunOutcome, EngineError> {
        // 1. Apply per-RUN-step mutations to the spec, then wrap the
        //    bundle's rootfs in an overlay. The overlay's `merged` dir
        //    becomes the container's actual rootfs; its `upper` is the
        //    captured diff we return.
        apply_run_spec_to_bundle(bundle, spec)?;

        let overlay = Overlay::mount(bundle.rootfs())?;
        rewrite_root_to_overlay(bundle, overlay.merged())?;
        bundle.write_spec()?;

        // 2. Hand the bundle to libcontainer.
        //
        // Map any LibcontainerError → EngineError::Runtime carrying the
        // original error as `source`.
        let bundle_path = bundle.path().to_path_buf();
        let container_id = spec.id.clone();
        let state_root = self.state_root.clone();

        let mut container = ContainerBuilder::new(container_id.clone(), SyscallType::default())
            .with_root_path(state_root)
            .map_err(|e| {
                EngineError::runtime(
                    format!("ContainerBuilder::with_root_path: {e}"),
                    Some(Box::new(e)),
                )
            })?
            .as_init(&bundle_path)
            .with_systemd(false)
            .with_detach(false)
            .build()
            .map_err(|e| {
                EngineError::runtime(format!("Container build failed: {e}"), Some(Box::new(e)))
            })?;

        // 3. Start the container and wait for its init process to exit.
        container.start().map_err(|e| {
            EngineError::runtime(format!("Container start failed: {e}"), Some(Box::new(e)))
        })?;

        let exit_code = wait_for_container_exit(&container)?;

        // 4. Tear down container state.
        let _ = container.delete(true);

        // 5. Snapshot the upper-dir before the overlay drops.
        let upper_dir = overlay.persist_upper()?;

        Ok(RunOutcome {
            exit_code: Some(exit_code),
            stdout: Vec::new(),
            stderr: Vec::new(),
            upper_dir: Some(upper_dir),
        })
    }
}

/// Update the bundle's runtime spec to point `root.path` at the overlay's
/// merged directory. Backends call this after [`Overlay::mount`] so the
/// container runtime sees the overlay rather than the bare lower layer.
fn rewrite_root_to_overlay(
    bundle: &mut Bundle,
    merged: &std::path::Path,
) -> Result<(), EngineError> {
    use oci_spec::runtime::RootBuilder;
    let spec = bundle.spec_mut();
    let root = RootBuilder::default()
        .path(merged.to_path_buf())
        .readonly(false)
        .build()
        .map_err(|e| {
            EngineError::runtime(format!("RootBuilder rejected merged path: {e}"), None)
        })?;
    spec.set_root(Some(root));
    Ok(())
}

/// Wait for the container's init process to exit and return its
/// numeric exit code (or `137` for SIGKILL etc. — best-effort signal
/// translation).
fn wait_for_container_exit(
    container: &libcontainer::container::Container,
) -> Result<i32, EngineError> {
    let Some(pid) = container.pid() else {
        return Err(EngineError::runtime(
            "container has no PID after start (libcontainer didn't fork an init?)",
            None,
        ));
    };
    let status = waitpid(pid, None).map_err(|e| {
        EngineError::runtime(format!("waitpid({pid}) failed: {e}"), Some(Box::new(e)))
    })?;
    Ok(match status {
        WaitStatus::Exited(_, code) => code,
        WaitStatus::Signaled(_, sig, _) => 128 + (sig as i32),
        WaitStatus::Stopped(_, _)
        | WaitStatus::PtraceEvent(_, _, _)
        | WaitStatus::PtraceSyscall(_)
        | WaitStatus::Continued(_)
        | WaitStatus::StillAlive => -1,
    })
}
