//! Youki-`libcontainer`-backed [`ContainerRuntime`].
//!
//! Thin wrapper around `libcontainer::container::ContainerBuilder`:
//! installs the per-RUN-step `RunSpec` mutations onto the bundle's
//! `config.json`, drives the builder through `as_init → build → start →
//! waitpid → delete`, and returns the exit status.
//!
//! **Out of scope (intentional):** overlay setup, upper-dir capture,
//! image-config persistence between steps. Those are caller concerns —
//! see [`crate::overlay::Overlay`] and the per-target lowering code in
//! `umf-builder` for the orchestration layer.
//!
//! ## Privilege requirement
//!
//! Kernel namespaces + cgroup setup are libcontainer's job; the backend
//! doesn't request additional capabilities beyond what libcontainer
//! needs for an unprivileged init. Rootless support depends on the
//! host having user-namespace setup and (if the caller wraps with
//! [`crate::overlay::Overlay`]) `CAP_SYS_ADMIN` for the overlay mount,
//! which is the actual blocker — see #84.

use std::path::PathBuf;

use libcontainer::container::builder::ContainerBuilder;
use libcontainer::syscall::syscall::SyscallType;
use nix::sys::wait::{WaitStatus, waitpid};

use crate::backends::noop::apply_run_spec_to_bundle;
use crate::bundle::Bundle;
use crate::error::EngineError;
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
    #[tracing::instrument(
        level = "info",
        name = "umf.engine.run_step",
        skip(self, bundle, spec),
        fields(id = %spec.id, argv_len = spec.argv.len())
    )]
    fn run(&self, bundle: &mut Bundle, spec: &RunSpec) -> Result<RunOutcome, EngineError> {
        // 1. Install the per-RUN-step mutations on the spec and flush to disk.
        apply_run_spec_to_bundle(bundle, spec)?;
        bundle.write_spec()?;

        // 2. Drive libcontainer through build → start → wait → delete.
        let exit_code = drive_container(&spec.id, bundle.path(), &self.state_root)?;

        Ok(RunOutcome {
            exit_code: Some(exit_code),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    }
}

/// Drive a libcontainer instance through its full lifecycle:
/// `as_init → build → start → waitpid → delete`, returning the init
/// process's exit code.
///
/// Shared by [`LibcontainerRuntime::run`] (per-RUN-step execution) and
/// [`crate::run::run_image`] (`umf run <ref>`) — both prepare a bundle's
/// `config.json` then drive it identically. The container's state files
/// land under `state_root`, keyed by `container_id`.
///
/// State teardown via `Container::delete` is best-effort: the exit code is
/// already captured by then, so a delete failure is informational and does
/// not fail the call.
///
/// # Errors
/// [`EngineError::Runtime`] if the builder, start, or `waitpid` step fails.
pub(crate) fn drive_container(
    container_id: &str,
    bundle_path: &std::path::Path,
    state_root: &std::path::Path,
) -> Result<i32, EngineError> {
    let mut container = ContainerBuilder::new(container_id.to_string(), SyscallType::default())
        .with_root_path(state_root.to_path_buf())
        .map_err(|e| {
            EngineError::runtime(
                format!("ContainerBuilder::with_root_path: {e}"),
                Some(Box::new(e)),
            )
        })?
        .as_init(bundle_path)
        .with_systemd(false)
        .with_detach(false)
        .build()
        .map_err(|e| {
            EngineError::runtime(format!("Container build failed: {e}"), Some(Box::new(e)))
        })?;

    container.start().map_err(|e| {
        EngineError::runtime(format!("Container start failed: {e}"), Some(Box::new(e)))
    })?;

    let exit_code = wait_for_container_exit(&container)?;

    // Best-effort cleanup of libcontainer state. We've already captured
    // the exit code; a delete failure is informational.
    let _ = container.delete(true);

    Ok(exit_code)
}

/// Wait for the container's init process to exit and return its
/// numeric exit code (or `128 + signal` for signal kills — best-effort
/// translation).
pub(crate) fn wait_for_container_exit(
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
