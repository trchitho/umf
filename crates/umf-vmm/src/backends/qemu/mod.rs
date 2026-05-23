//! QEMU/KVM backend for [`crate::VmRuntime`].
//!
//! Spawns `qemu-system-<arch>` as a subprocess (the one unavoidable
//! `Command::new` lives in [`spawn`]) and controls it via QMP using the
//! `qapi` crate's tokio variant. Everything after spawn — boot-wait,
//! status, graceful shutdown — goes through typed QMP commands; no
//! string parsing of qemu's output.

pub mod spawn;

use std::time::Duration;

use async_trait::async_trait;
use qapi::futures::QmpStreamTokio;
use qapi::qmp;
use qapi::qmp::RunState;
use tokio::time::{Instant, sleep};
use tracing::{debug, info, warn};

use crate::error::VmError;
use crate::handle::VmHandle;
use crate::runtime::{VmInfo, VmRuntime, VmSpec, VmStatus};

/// QEMU/KVM impl of [`VmRuntime`].
///
/// Stateless apart from the binary name — instances are cheap to clone
/// and share. The binary name is configurable so cross-arch callers can
/// pick `qemu-system-aarch64` etc.
#[derive(Debug, Clone)]
pub struct QemuRuntime {
    /// Name of the `qemu-system-<arch>` binary on `PATH`. Default
    /// `qemu-system-x86_64`.
    binary: String,
    /// Grace period for ACPI `system_powerdown` before we fall back to
    /// `quit`. Default 30 s.
    graceful_shutdown_timeout: Duration,
}

impl Default for QemuRuntime {
    fn default() -> Self {
        Self {
            binary: "qemu-system-x86_64".to_string(),
            graceful_shutdown_timeout: Duration::from_secs(30),
        }
    }
}

impl QemuRuntime {
    /// Build a runtime that uses `binary` (e.g. `qemu-system-aarch64`)
    /// for cross-arch invocations.
    #[must_use]
    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            ..Self::default()
        }
    }

    /// Override the ACPI shutdown grace period.
    #[must_use]
    pub fn with_graceful_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.graceful_shutdown_timeout = timeout;
        self
    }

    /// Borrow the binary name (for `umf doctor` surfacing).
    #[must_use]
    pub fn binary(&self) -> &str {
        &self.binary
    }
}

/// Open a QMP channel over the Unix socket the QEMU spawn helper exposed.
///
/// QEMU listens with `,server,nowait` so the bind happens before we
/// connect, but the listen-then-accept race means our first few
/// `connect`s can fail with `ConnectionRefused`. We retry briefly to
/// absorb that.
async fn open_qmp(
    socket: &std::path::Path,
) -> Result<
    qapi::futures::QapiStream<
        QmpStreamTokio<tokio::io::ReadHalf<tokio::net::UnixStream>>,
        QmpStreamTokio<tokio::io::WriteHalf<tokio::net::UnixStream>>,
    >,
    VmError,
> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match QmpStreamTokio::open_uds(socket).await {
            Ok(negotiation) => {
                let stream = negotiation
                    .negotiate()
                    .await
                    .map_err(|e| VmError::Control(format!("QMP negotiate: {e}")))?;
                return Ok(stream);
            }
            Err(_) if Instant::now() < deadline => {
                sleep(Duration::from_millis(50)).await;
            }
            Err(err) => {
                return Err(VmError::Control(format!(
                    "couldn't connect to QMP socket {sock}: {err}",
                    sock = socket.display(),
                )));
            }
        }
    }
}

fn run_state_to_vm_status(state: RunState) -> VmStatus {
    match state {
        RunState::running => VmStatus::Running,
        RunState::paused | RunState::prelaunch | RunState::suspended => VmStatus::Paused,
        RunState::shutdown | RunState::guest_panicked => VmStatus::ShuttingDown,
        RunState::internal_error | RunState::io_error | RunState::watchdog => {
            VmStatus::ShuttingDown
        }
        RunState::debug
        | RunState::inmigrate
        | RunState::postmigrate
        | RunState::finish_migrate
        | RunState::restore_vm
        | RunState::save_vm
        | RunState::colo => VmStatus::Booting,
    }
}

#[async_trait]
impl VmRuntime for QemuRuntime {
    #[tracing::instrument(level = "info",
        name = "umf.vmm.qemu.create", skip(self, spec), fields(binary = %self.binary))]
    async fn create(&self, spec: &VmSpec) -> Result<VmHandle, VmError> {
        spawn::spawn_qemu(&self.binary, spec).await
    }

    #[tracing::instrument(level = "info",
        name = "umf.vmm.qemu.boot", skip(self, vm), fields(id = %vm.id))]
    async fn boot(&self, vm: &mut VmHandle) -> Result<(), VmError> {
        let Some(socket) = vm.control_socket.clone() else {
            debug!(id = %vm.id, "qemu boot: no control channel; nothing to wait for");
            return Ok(());
        };
        let mut qmp = open_qmp(&socket).await?;

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = qmp
                .execute(qmp::query_status {})
                .await
                .map_err(|e| VmError::Control(format!("QMP query-status: {e}")))?;
            if matches!(status.status, RunState::running) {
                info!(id = %vm.id, "qemu boot: guest running");
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(VmError::BootFailed(format!(
                    "guest did not reach `running` within 60s (last status: {:?})",
                    status.status,
                )));
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    #[tracing::instrument(level = "info",
        name = "umf.vmm.qemu.info", skip(self, vm), fields(id = %vm.id))]
    async fn info(&self, vm: &VmHandle) -> Result<VmInfo, VmError> {
        let Some(socket) = vm.control_socket.clone() else {
            return Ok(VmInfo {
                status: VmStatus::Stopped,
                detail: "no control channel (ControlMode::None)".to_string(),
            });
        };
        let mut qmp = open_qmp(&socket).await?;
        let status = qmp
            .execute(qmp::query_status {})
            .await
            .map_err(|e| VmError::Control(format!("QMP query-status: {e}")))?;
        Ok(VmInfo {
            status: run_state_to_vm_status(status.status),
            detail: format!("{:?}", status.status),
        })
    }

    #[tracing::instrument(
        level = "info",
        name = "umf.vmm.qemu.shutdown",
        skip(self, vm),
        fields(id = %vm.id, graceful = graceful)
    )]
    async fn shutdown(&self, vm: &mut VmHandle, graceful: bool) -> Result<(), VmError> {
        let Some(socket) = vm.control_socket.clone() else {
            if let Some(child) = vm.child.as_mut() {
                let _ = child.start_kill();
            }
            return Ok(());
        };
        let mut qmp = open_qmp(&socket).await?;

        if graceful {
            qmp.execute(qmp::system_powerdown {})
                .await
                .map_err(|e| VmError::Control(format!("QMP system_powerdown: {e}")))?;
            let deadline = Instant::now() + self.graceful_shutdown_timeout;
            while Instant::now() < deadline {
                if let Some(child) = vm.child.as_mut()
                    && child.try_wait().map_err(VmError::Io)?.is_some()
                {
                    return Ok(());
                }
                if let Ok(info) = qmp.execute(qmp::query_status {}).await
                    && matches!(info.status, RunState::shutdown)
                {
                    return Ok(());
                }
                sleep(Duration::from_millis(200)).await;
            }
            warn!(
                id = %vm.id,
                "qemu graceful shutdown timed out; sending QMP `quit`"
            );
            // Fall through to the hard-stop path.
        }

        if qmp.execute(qmp::quit {}).await.is_err()
            && let Some(child) = vm.child.as_mut()
        {
            let _ = child.start_kill();
        }
        Ok(())
    }

    #[tracing::instrument(level = "info",
        name = "umf.vmm.qemu.wait", skip(self, vm), fields(id = %vm.id))]
    async fn wait(&self, vm: &mut VmHandle) -> Result<Option<i32>, VmError> {
        let Some(mut child) = vm.child.take() else {
            return Ok(None);
        };
        let status = child.wait().await.map_err(VmError::Io)?;
        Ok(status.code())
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn default_runtime_uses_x86_64_binary() {
        let rt = QemuRuntime::default();
        assert_eq!(rt.binary(), "qemu-system-x86_64");
    }

    #[test]
    fn with_binary_overrides() {
        let rt = QemuRuntime::with_binary("qemu-system-aarch64");
        assert_eq!(rt.binary(), "qemu-system-aarch64");
    }

    #[test]
    fn run_state_mapping_covers_expected_buckets() {
        assert_eq!(run_state_to_vm_status(RunState::running), VmStatus::Running);
        assert_eq!(run_state_to_vm_status(RunState::paused), VmStatus::Paused);
        assert_eq!(
            run_state_to_vm_status(RunState::prelaunch),
            VmStatus::Paused
        );
        assert_eq!(
            run_state_to_vm_status(RunState::shutdown),
            VmStatus::ShuttingDown,
        );
        assert_eq!(
            run_state_to_vm_status(RunState::guest_panicked),
            VmStatus::ShuttingDown,
        );
        assert_eq!(
            run_state_to_vm_status(RunState::internal_error),
            VmStatus::ShuttingDown,
        );
        assert_eq!(run_state_to_vm_status(RunState::debug), VmStatus::Booting);
        assert_eq!(
            run_state_to_vm_status(RunState::inmigrate),
            VmStatus::Booting,
        );
    }
}
