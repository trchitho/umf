//! The `VmRuntime` trait and its supporting value types.

use std::path::PathBuf;

use async_trait::async_trait;

use crate::error::VmError;
use crate::handle::VmHandle;

/// What the runtime should boot.
#[derive(Debug, Clone)]
pub enum BootSource {
    /// Boot a finished disk image (the `umf run` shape). The disk
    /// carries its own bootloader + ESP + rootfs; the VMM hands control
    /// to firmware which finds the EFI loader and continues.
    Disk {
        /// Absolute path to the sparse raw disk image.
        path: PathBuf,
        /// Optional firmware override (OVMF / EDK II). When `None`, the
        /// backend uses its default UEFI firmware (`-bios` lookup for
        /// QEMU, `--firmware` for Cloud Hypervisor).
        firmware: Option<PathBuf>,
    },
    /// Direct kernel boot (the per-RUN micro-VM shape used by the build
    /// path's `vm_runner`). Skips firmware + bootloader entirely; the
    /// VMM jumps straight to the kernel with the supplied initrd +
    /// command line.
    ///
    /// Reserved for the vm_runner migration tracked as a follow-up;
    /// not exercised by the run-path today.
    DirectKernel {
        /// Path to the kernel image (vmlinuz).
        kernel: PathBuf,
        /// Path to the initramfs.
        initrd: PathBuf,
        /// Kernel command line (`console=ttyS0 ...`).
        cmdline: String,
    },
}

/// Display surface the guest connects to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayMode {
    /// No display; serial console only (default for `umf run` headless).
    None,
    /// Spawn the VMM's native graphical window (SDL/GTK).
    Window,
}

/// How the host talks to the VMM after spawn. The backend's lifecycle
/// methods are best-effort no-ops when [`Self::None`].
#[derive(Debug, Clone)]
pub enum ControlMode {
    /// Open a control channel after spawn. The backend supplies the
    /// socket path; the host can issue `info` / `shutdown` / hotplug
    /// commands.
    Channel,
    /// One-shot — spawn and `wait` only. No status queries, no graceful
    /// shutdown commands. Used by the build-path's per-RUN micro-VMs
    /// where the guest powers itself off when its work is done.
    None,
}

/// One host:guest port forward (user-mode networking).
#[derive(Debug, Clone, Copy)]
pub struct PortForward {
    /// Port on the host the VMM should bind. `0` ⇒ kernel picks.
    pub host_port: u16,
    /// Port inside the guest the host port maps to.
    pub guest_port: u16,
    /// TCP (`true`) or UDP (`false`).
    pub tcp: bool,
}

/// The spec a [`VmRuntime`] consumes to spawn one VM.
#[derive(Debug, Clone)]
pub struct VmSpec {
    /// What to boot.
    pub boot: BootSource,
    /// Guest RAM in MiB.
    pub memory_mib: u32,
    /// Guest vCPU count.
    pub cpus: u32,
    /// Enable hardware acceleration when available. The backend probes
    /// `/dev/kvm` (or the equivalent) and falls back to software
    /// emulation if the device isn't accessible — this flag is the
    /// "would like KVM" hint, not a hard requirement.
    pub kvm: bool,
    /// Headless or graphical.
    pub display: DisplayMode,
    /// Port forwards (host:guest). Implemented via user-mode
    /// networking; bridge / tap configuration is out of scope.
    pub port_forwards: Vec<PortForward>,
    /// How the host controls the guest after spawn.
    pub control: ControlMode,
}

impl VmSpec {
    /// Sensible defaults for the `umf run` use case: 1 GiB RAM, 2 vCPUs,
    /// KVM enabled, headless, QMP-controllable, no port forwards.
    #[must_use]
    pub fn from_disk(disk: PathBuf) -> Self {
        Self {
            boot: BootSource::Disk {
                path: disk,
                firmware: None,
            },
            memory_mib: 1024,
            cpus: 2,
            kvm: true,
            display: DisplayMode::None,
            port_forwards: Vec::new(),
            control: ControlMode::Channel,
        }
    }
}

/// Coarse VM lifecycle state surfaced by [`VmRuntime::info`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmStatus {
    /// VMM has spawned but the guest isn't running yet (firmware /
    /// bootloader stage).
    Booting,
    /// Guest is running.
    Running,
    /// Guest is paused (suspend / breakpoint).
    Paused,
    /// Guest has shut down; VMM process may still be live.
    ShuttingDown,
    /// VMM process has exited.
    Stopped,
}

/// Snapshot of the VM's state at the time of [`VmRuntime::info`].
#[derive(Debug, Clone)]
pub struct VmInfo {
    /// Coarse lifecycle state.
    pub status: VmStatus,
    /// Free-form backend-specific detail (e.g. QMP's `query-status`
    /// `status` string). Useful for logging; structured data goes in
    /// the typed fields above.
    pub detail: String,
}

/// A VMM control surface — spawn, boot-wait, query, shutdown, wait.
///
/// One impl per backend (QEMU, Cloud Hypervisor, future Firecracker).
/// All methods are async because the underlying control channels
/// (QMP, REST over Unix socket) are async-first.
#[async_trait]
pub trait VmRuntime: Send + Sync {
    /// Spawn the VMM with `spec` applied. Returns a handle the caller
    /// drives through the rest of the trait. The VMM process is alive
    /// when this returns; the guest may still be in firmware/bootloader
    /// stage — use [`Self::boot`] to wait until it's running.
    ///
    /// # Errors
    /// [`VmError::BinaryNotFound`], [`VmError::InputUnusable`],
    /// [`VmError::Io`], or a backend-specific [`VmError::Backend`].
    async fn create(&self, spec: &VmSpec) -> Result<VmHandle, VmError>;

    /// Block until the guest reports `Running` (or the deadline expires).
    /// No-op when [`ControlMode::None`] — there's no channel to query.
    ///
    /// # Errors
    /// [`VmError::Control`] if the channel breaks; [`VmError::BootFailed`]
    /// if the VMM exits before the guest comes up.
    async fn boot(&self, vm: &mut VmHandle) -> Result<(), VmError>;

    /// Query coarse status via the control channel. Returns
    /// [`VmStatus::Stopped`] when [`ControlMode::None`] — the runtime
    /// doesn't know what stage the guest is in without QMP/REST.
    ///
    /// # Errors
    /// [`VmError::Control`].
    async fn info(&self, vm: &VmHandle) -> Result<VmInfo, VmError>;

    /// Ask the guest to shut down. When `graceful=true` the backend
    /// sends an ACPI / `system_powerdown` / `vm.shutdown` request and
    /// waits up to its internal deadline; when `false` (or after the
    /// deadline) it kills the VMM process. After this returns, the VMM
    /// process may still be live — call [`Self::wait`] to collect the
    /// exit status.
    ///
    /// # Errors
    /// [`VmError::Control`], [`VmError::ShutdownTimeout`],
    /// [`VmError::Backend`].
    async fn shutdown(&self, vm: &mut VmHandle, graceful: bool) -> Result<(), VmError>;

    /// Wait for the VMM process to exit. Returns its raw exit code
    /// (`Some(n)`) or `None` if the process was killed by a signal.
    ///
    /// # Errors
    /// [`VmError::Io`] from the underlying child wait.
    async fn wait(&self, vm: &mut VmHandle) -> Result<Option<i32>, VmError>;
}
