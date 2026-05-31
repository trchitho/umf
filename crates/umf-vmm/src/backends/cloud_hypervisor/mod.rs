//! Cloud Hypervisor backend for [`crate::VmRuntime`].
//!
//! Spawns `cloud-hypervisor` as a subprocess (the one unavoidable
//! `Command::new` lives in [`spawn`]) and controls it over its REST
//! API via the [`cloud_hypervisor_client`] crate (auto-generated from
//! the upstream OpenAPI YAML — see `xtask regen-ch-client` for the
//! fallback regeneration path if the published crate ever lags
//! upstream).

pub mod spawn;

use std::time::Duration;

use async_trait::async_trait;
use cloud_hypervisor_client::SocketBasedApiClient;
use cloud_hypervisor_client::apis::DefaultApi;
use cloud_hypervisor_client::models::{
    CpusConfig, DiskConfig, MemoryConfig, PayloadConfig, VmConfig, VmInfo as ChVmInfo, VmState,
};
use cloud_hypervisor_client::socket_based_api_client;
use tokio::time::{Instant, sleep};
use tracing::{debug, info, warn};

use crate::error::VmError;
use crate::handle::VmHandle;
use crate::runtime::{BootSource, Firmware, VmInfo, VmRuntime, VmSpec, VmStatus};

/// Cloud Hypervisor impl of [`VmRuntime`].
///
/// Mirrors the [`super::qemu::QemuRuntime`] shape: stateless apart
/// from the binary name + a configurable graceful-shutdown timeout.
#[derive(Debug, Clone)]
pub struct CloudHypervisorRuntime {
    /// Name of the `cloud-hypervisor` binary on `PATH`. Override via
    /// [`Self::with_binary`] for non-standard install paths.
    binary: String,
    /// Grace period for ACPI `power_button_vm` before we fall back to
    /// `shutdown_vmm`. Default 30 s.
    graceful_shutdown_timeout: Duration,
}

impl Default for CloudHypervisorRuntime {
    fn default() -> Self {
        Self {
            binary: "cloud-hypervisor".to_string(),
            graceful_shutdown_timeout: Duration::from_secs(30),
        }
    }
}

impl CloudHypervisorRuntime {
    /// Build a runtime that uses `binary` instead of the default
    /// `cloud-hypervisor`.
    #[must_use]
    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
            ..Self::default()
        }
    }

    /// Borrow the binary name (for `umf doctor` surfacing).
    #[must_use]
    pub fn binary(&self) -> &str {
        &self.binary
    }
}

fn open_client(socket: &std::path::Path) -> SocketBasedApiClient {
    socket_based_api_client(socket)
}

/// Per-request timeout for a single cloud-hypervisor REST control call, so a
/// wedged-but-connected daemon (guest stalled, VMM hung) can't hang the caller
/// forever (#236). The boot/shutdown poll loops only check their deadline
/// *between* calls.
const CH_RPC_TIMEOUT: Duration = Duration::from_secs(10);

/// Wait briefly for the daemon to start accepting REST commands. The
/// `--api-socket path=...` bind is the daemon's first action after
/// argv parse, but the listen-then-accept race still leaves room for
/// a few early connection-refused responses. `vmm_ping_get` is the
/// canonical "is the daemon ready" probe.
async fn wait_for_daemon(client: &SocketBasedApiClient) -> Result<(), VmError> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match client.vmm_ping_get().await {
            Ok(_) => return Ok(()),
            Err(_) if Instant::now() < deadline => {
                sleep(Duration::from_millis(50)).await;
            }
            Err(err) => {
                return Err(VmError::Control(format!(
                    "cloud-hypervisor daemon never came up: {err:?}",
                )));
            }
        }
    }
}

fn vm_state_to_vm_status(state: VmState) -> VmStatus {
    match state {
        VmState::Created => VmStatus::Booting,
        VmState::Running => VmStatus::Running,
        VmState::Paused => VmStatus::Paused,
        VmState::Shutdown => VmStatus::ShuttingDown,
    }
}

/// Translate our `VmSpec` into a `cloud_hypervisor_client::models::VmConfig`.
///
/// Constraints:
///
/// - Cloud Hypervisor cannot boot a raw disk without a `payload`
///   (kernel or firmware). We require the caller to supply a firmware
///   path via `BootSource::Disk { firmware: Some(...) }` — the CLI
///   surfaces this as `--firmware PATH`.
/// - Direct-kernel boot is not implemented in this PR (no caller for
///   it yet); when the build-path migration lands we'll fill in the
///   `kernel` / `initramfs` / `cmdline` fields here.
fn build_vm_config(spec: &VmSpec) -> Result<VmConfig, VmError> {
    let payload = match &spec.boot {
        BootSource::Disk { firmware, .. } => {
            let firmware = firmware.as_ref().ok_or_else(|| {
                VmError::backend(
                    "cloud-hypervisor requires --firmware PATH (it cannot boot a raw disk \
                     without a firmware payload — pass an OVMF / EDK II image)",
                    None,
                )
            })?;
            // Cloud Hypervisor takes a single firmware payload. A single-file
            // blob maps directly; for a split CODE/VARS layout we hand it the
            // CODE half (its `CLOUDHV.fd` / OVMF builds carry the variable
            // store internally, so there is no separate VARS pflash to wire).
            let fw_path = match firmware {
                Firmware::Bios(p) => p,
                Firmware::Pflash { code, .. } => code,
            };
            let mut p = PayloadConfig::new();
            p.firmware = Some(fw_path.to_string_lossy().into_owned());
            p
        }
        BootSource::DirectKernel {
            kernel,
            initrd,
            cmdline,
        } => {
            let mut p = PayloadConfig::new();
            p.kernel = Some(kernel.to_string_lossy().into_owned());
            p.initramfs = Some(initrd.to_string_lossy().into_owned());
            p.cmdline = Some(cmdline.clone());
            p
        }
    };

    let mut cfg = VmConfig::new(payload);
    let cpu_count = i32::try_from(spec.cpus).unwrap_or(i32::MAX);
    let mut cpus = CpusConfig::new(cpu_count, cpu_count);
    cpus.boot_vcpus = cpu_count;
    cfg.cpus = Some(cpus);
    let mem_size = i64::from(spec.memory_mib) * 1024 * 1024;
    let mut mem = MemoryConfig::new(mem_size);
    mem.size = mem_size;
    cfg.memory = Some(mem);

    if let BootSource::Disk { path, .. } = &spec.boot {
        let mut disk = DiskConfig::new();
        disk.path = Some(path.to_string_lossy().into_owned());
        cfg.disks = Some(vec![disk]);
    }

    if !spec.port_forwards.is_empty() {
        // Host port-forwarding isn't wired for cloud-hypervisor yet (only
        // the qemu backend implements it, via `-netdev user,hostfwd=`).
        // Refuse rather than silently hand back a non-functional NIC, so
        // the caller learns the flag had no effect.
        return Err(VmError::backend(
            "port forwarding is not supported on the cloud-hypervisor backend yet; \
             re-run with `--vmm qemu`, or drop the port-forward flags",
            None,
        ));
    }

    Ok(cfg)
}

#[async_trait]
impl VmRuntime for CloudHypervisorRuntime {
    #[tracing::instrument(level = "info",
        name = "umf.vmm.ch.create", skip(self, spec), fields(binary = %self.binary))]
    async fn create(&self, spec: &VmSpec) -> Result<VmHandle, VmError> {
        let handle = spawn::spawn_cloud_hypervisor(&self.binary, spec).await?;

        // Build the VM but don't boot it yet — `boot` does that as the
        // separate trait method so callers can split create / boot if
        // they want pre-boot diagnostics.
        let Some(socket) = handle.control_socket.clone() else {
            return Err(VmError::backend(
                "cloud-hypervisor spawn returned no control socket (bug)",
                None,
            ));
        };
        let client = open_client(&socket);
        wait_for_daemon(&client).await?;

        let config = build_vm_config(spec)?;
        tokio::time::timeout(CH_RPC_TIMEOUT, client.create_vm(config))
            .await
            .map_err(|_| VmError::Control("cloud-hypervisor create_vm timed out".into()))?
            .map_err(|err| VmError::Control(format!("cloud-hypervisor create_vm: {err:?}")))?;

        debug!(id = %handle.id, "cloud-hypervisor: vm.create succeeded");
        Ok(handle)
    }

    #[tracing::instrument(level = "info",
        name = "umf.vmm.ch.boot", skip(self, vm), fields(id = %vm.id))]
    async fn boot(&self, vm: &mut VmHandle) -> Result<(), VmError> {
        let Some(socket) = vm.control_socket.clone() else {
            debug!(id = %vm.id, "cloud-hypervisor boot: no control socket; nothing to wait for");
            return Ok(());
        };
        let client = open_client(&socket);
        tokio::time::timeout(CH_RPC_TIMEOUT, client.boot_vm())
            .await
            .map_err(|_| VmError::Control("cloud-hypervisor boot_vm timed out".into()))?
            .map_err(|err| VmError::Control(format!("cloud-hypervisor boot_vm: {err:?}")))?;

        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let info = tokio::time::timeout(CH_RPC_TIMEOUT, client.vm_info_get())
                .await
                .map_err(|_| VmError::Control("cloud-hypervisor vm_info_get timed out".into()))?
                .map_err(|err| {
                    VmError::Control(format!("cloud-hypervisor vm_info_get: {err:?}"))
                })?;
            if matches!(info.state, VmState::Running) {
                info!(id = %vm.id, "cloud-hypervisor boot: guest running");
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(VmError::BootFailed(format!(
                    "guest did not reach `Running` within 60s (last state: {:?})",
                    info.state,
                )));
            }
            sleep(Duration::from_millis(100)).await;
        }
    }

    #[tracing::instrument(level = "info",
        name = "umf.vmm.ch.info", skip(self, vm), fields(id = %vm.id))]
    async fn info(&self, vm: &VmHandle) -> Result<VmInfo, VmError> {
        let Some(socket) = vm.control_socket.clone() else {
            return Ok(crate::backends::common::no_control_info());
        };
        let client = open_client(&socket);
        let info: ChVmInfo = tokio::time::timeout(CH_RPC_TIMEOUT, client.vm_info_get())
            .await
            .map_err(|_| VmError::Control("cloud-hypervisor vm_info_get timed out".into()))?
            .map_err(|err| VmError::Control(format!("cloud-hypervisor vm_info_get: {err:?}")))?;
        Ok(VmInfo {
            status: vm_state_to_vm_status(info.state),
            detail: format!("{:?}", info.state),
        })
    }

    #[tracing::instrument(
        level = "info",
        name = "umf.vmm.ch.shutdown",
        skip(self, vm),
        fields(id = %vm.id, graceful = graceful)
    )]
    async fn shutdown(&self, vm: &mut VmHandle, graceful: bool) -> Result<(), VmError> {
        let Some(socket) = vm.control_socket.clone() else {
            crate::backends::common::kill_child(vm);
            return Ok(());
        };
        let client = open_client(&socket);

        if graceful {
            tokio::time::timeout(CH_RPC_TIMEOUT, client.power_button_vm())
                .await
                .map_err(|_| VmError::Control("cloud-hypervisor power_button_vm timed out".into()))?
                .map_err(|err| {
                    VmError::Control(format!("cloud-hypervisor power_button_vm: {err:?}"))
                })?;
            let deadline = Instant::now() + self.graceful_shutdown_timeout;
            while Instant::now() < deadline {
                if let Some(child) = vm.child.as_mut()
                    && child.try_wait().map_err(VmError::Io)?.is_some()
                {
                    return Ok(());
                }
                if let Some(info) = tokio::time::timeout(CH_RPC_TIMEOUT, client.vm_info_get())
                    .await
                    .ok()
                    .and_then(Result::ok)
                    && matches!(info.state, VmState::Shutdown)
                {
                    // The VM stopped but the daemon may still be alive
                    // (cloud-hypervisor doesn't auto-exit on guest
                    // shutdown unless told to). Ask the daemon to quit
                    // so `wait` returns promptly.
                    let _ = tokio::time::timeout(CH_RPC_TIMEOUT, client.shutdown_vmm()).await;
                    return Ok(());
                }
                sleep(Duration::from_millis(200)).await;
            }
            warn!(
                id = %vm.id,
                "cloud-hypervisor graceful shutdown timed out; killing daemon"
            );
            // Fall through to the hard-stop path.
        }

        let stop_failed = tokio::time::timeout(CH_RPC_TIMEOUT, client.shutdown_vmm())
            .await
            .map(|r| r.is_err())
            .unwrap_or(true);
        if stop_failed && let Some(child) = vm.child.as_mut() {
            let _ = child.start_kill();
        }
        Ok(())
    }

    #[tracing::instrument(level = "info",
        name = "umf.vmm.ch.wait", skip(self, vm), fields(id = %vm.id))]
    async fn wait(&self, vm: &mut VmHandle) -> Result<Option<i32>, VmError> {
        crate::backends::common::wait(vm).await
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn default_runtime_uses_cloud_hypervisor_binary() {
        let rt = CloudHypervisorRuntime::default();
        assert_eq!(rt.binary(), "cloud-hypervisor");
    }

    #[test]
    fn with_binary_overrides() {
        let rt = CloudHypervisorRuntime::with_binary("ch-alt");
        assert_eq!(rt.binary(), "ch-alt");
    }

    #[test]
    fn vm_state_mapping_covers_all_variants() {
        assert_eq!(vm_state_to_vm_status(VmState::Created), VmStatus::Booting);
        assert_eq!(vm_state_to_vm_status(VmState::Running), VmStatus::Running);
        assert_eq!(vm_state_to_vm_status(VmState::Paused), VmStatus::Paused);
        assert_eq!(
            vm_state_to_vm_status(VmState::Shutdown),
            VmStatus::ShuttingDown,
        );
    }

    #[test]
    fn build_vm_config_rejects_disk_without_firmware() {
        let spec = VmSpec::from_disk(PathBuf::from("/tmp/disk.img"));
        let err = build_vm_config(&spec).expect_err("missing firmware should reject");
        let msg = err.to_string();
        assert!(msg.contains("requires --firmware"), "got: {msg}");
        assert!(msg.contains("OVMF") || msg.contains("EDK II"), "got: {msg}");
    }

    #[test]
    fn build_vm_config_disk_with_firmware_succeeds() {
        let spec = VmSpec {
            boot: BootSource::Disk {
                path: PathBuf::from("/tmp/disk.img"),
                firmware: Some(Firmware::Bios(PathBuf::from(
                    "/usr/share/edk2/x64/CLOUDHV.fd",
                ))),
            },
            ..VmSpec::from_disk(PathBuf::from("/unused"))
        };
        let cfg = build_vm_config(&spec).expect("should build");
        assert!(cfg.payload.firmware.is_some());
        let disks = cfg.disks.expect("disks set");
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].path.as_deref(), Some("/tmp/disk.img"));
    }

    #[test]
    fn build_vm_config_split_firmware_uses_code_half() {
        // Cloud Hypervisor has no separate VARS pflash; the split layout
        // collapses to its CODE path as the single firmware payload.
        let spec = VmSpec {
            boot: BootSource::Disk {
                path: PathBuf::from("/tmp/disk.img"),
                firmware: Some(Firmware::Pflash {
                    code: PathBuf::from("/usr/share/OVMF/OVMF_CODE.fd"),
                    vars: PathBuf::from("/usr/share/OVMF/OVMF_VARS.fd"),
                }),
            },
            ..VmSpec::from_disk(PathBuf::from("/unused"))
        };
        let cfg = build_vm_config(&spec).expect("should build");
        assert_eq!(
            cfg.payload.firmware.as_deref(),
            Some("/usr/share/OVMF/OVMF_CODE.fd"),
        );
    }

    #[test]
    fn build_vm_config_propagates_cpus_and_memory() {
        let spec = VmSpec {
            boot: BootSource::Disk {
                path: PathBuf::from("/disk"),
                firmware: Some(Firmware::Bios(PathBuf::from("/fw"))),
            },
            memory_mib: 2048,
            cpus: 4,
            ..VmSpec::from_disk(PathBuf::from("/unused"))
        };
        let cfg = build_vm_config(&spec).expect("build");
        let cpus = cfg.cpus.expect("cpus set");
        assert_eq!(cpus.boot_vcpus, 4_i32);
        let mem = cfg.memory.expect("memory set");
        assert_eq!(mem.size, 2048_i64 * 1024 * 1024);
    }

    #[test]
    fn build_vm_config_rejects_port_forwards() {
        let spec = VmSpec {
            boot: BootSource::Disk {
                path: PathBuf::from("/disk"),
                firmware: Some(Firmware::Bios(PathBuf::from("/fw"))),
            },
            port_forwards: vec![crate::runtime::PortForward {
                host_port: 8080,
                guest_port: 80,
                tcp: true,
            }],
            ..VmSpec::from_disk(PathBuf::from("/unused"))
        };
        let err =
            build_vm_config(&spec).expect_err("port forwards should reject on cloud-hypervisor");
        let msg = err.to_string();
        assert!(msg.contains("port forwarding"), "got: {msg}");
        assert!(msg.contains("qemu"), "got: {msg}");
    }
}
