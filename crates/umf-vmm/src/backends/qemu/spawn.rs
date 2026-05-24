//! The one and only `Command::new("qemu-system-*")` in `umf-vmm`.
//!
//! Everything after the process spawns goes through QMP (typed Rust via
//! the `qapi` crate). This module owns the argv assembly + the subprocess
//! lifecycle bring-up; the trait impl in [`super`] handles control.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use tempfile::TempDir;
use tokio::process::Command;
use tracing::debug;

use crate::error::VmError;
use crate::handle::VmHandle;
use crate::runtime::{BootSource, ControlMode, DisplayMode, PortForward, SerialMode, VmSpec};

// `validate_spec_inputs` lives in `crate::backends::common` — shared
// across the qemu + cloud-hypervisor backends so the fail-fast disk /
// firmware / kernel existence check is consistent.

/// Spawn `binary` (`qemu-system-x86_64`, `qemu-system-aarch64`, ...)
/// with `spec` applied. Returns a [`VmHandle`] with the live child + the
/// QMP socket path when [`ControlMode::Channel`] was requested.
pub async fn spawn_qemu(binary: &str, spec: &VmSpec) -> Result<VmHandle, VmError> {
    crate::backends::common::validate_spec_inputs(spec)?;

    // QMP socket lives in a per-VM tempdir so concurrent VMs can't
    // collide. The tempdir is leaked into the handle so it survives
    // as long as the VM does; cleanup happens when the caller drops
    // the handle.
    let (sock_dir, qmp_socket) = match spec.control {
        ControlMode::Channel => {
            let dir = TempDir::new()?;
            let sock = dir.path().join("qmp.sock");
            (Some(dir), Some(sock))
        }
        ControlMode::None => (None, None),
    };

    let id = format!("umf-vmm-{}", std::process::id());
    let args = build_qemu_args(spec, qmp_socket.as_deref(), &id);
    debug!(?args, "umf-vmm: qemu argv");

    let mut cmd = Command::new(binary);
    cmd.args(&args);
    cmd.stdin(Stdio::null());
    // Route stdout/stderr per the serial mode. Never *pipe* them: nothing
    // in this crate drains a pipe, and headless QEMU streams the whole
    // guest console to stdout via `-serial mon:stdio`, so an undrained pipe
    // fills the ~64 KiB OS buffer and deadlocks the VM mid-boot.
    //   * Inherit — forward the console + any QEMU start-up errors to the
    //     caller's terminal (`umf run`).
    //   * File    — the guest console is captured to the file; suppress
    //     QEMU's own chatter so it doesn't bleed into a build's stdout.
    match &spec.serial {
        SerialMode::Inherit => {
            cmd.stdout(Stdio::inherit());
            cmd.stderr(Stdio::inherit());
        }
        SerialMode::File(_) => {
            cmd.stdout(Stdio::null());
            cmd.stderr(Stdio::null());
        }
    }
    // Kill the VMM if its handle is dropped — e.g. a `wait` future cancelled
    // by a build-step timeout — so a stuck guest never orphans a qemu
    // process on the host.
    cmd.kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            VmError::BinaryNotFound(binary.to_string())
        } else {
            VmError::Io(err)
        }
    })?;

    // Leak the tempdir: the QMP socket needs to outlive this function.
    // The handle owns the cleanup story (today we just let the OS
    // reclaim on process exit; a future Drop impl could remove it).
    if let Some(dir) = sock_dir {
        let _ = dir.keep();
    }

    Ok(VmHandle {
        child: Some(child),
        control_socket: qmp_socket,
        id,
    })
}

/// Assemble the qemu argv from `spec`.
///
/// Split out so we can unit-test argv construction without spawning
/// anything. The behaviour matches what an operator would type by hand:
///
/// * `-machine q35,accel=kvm` when `spec.kvm` is set (falls back to TCG
///   when KVM was requested but not accessible — that's the runtime's
///   job to check; here we honour the spec at face value).
/// * `-m <MiB>` + `-smp <cpus>`.
/// * `-display none -serial mon:stdio` when [`DisplayMode::None`] so the
///   serial console + QMP monitor share stdio without a graphical window.
/// * `-qmp unix:<sock>,server,nowait` whenever [`ControlMode::Channel`]
///   was requested.
/// * Boot source: `-drive file=<disk>,if=virtio,format=raw` (+ `-bios`
///   for explicit firmware override) for `BootSource::Disk`; or
///   `-kernel <vmlinuz> -initrd <initrd> -append "<cmdline>"` for
///   `BootSource::DirectKernel`.
/// * `-netdev user,id=net0,hostfwd=tcp::<host>-:<guest>` (one `hostfwd`
///   per port forward) + `-device virtio-net-pci,netdev=net0`.
pub(crate) fn build_qemu_args(spec: &VmSpec, qmp_socket: Option<&Path>, id: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::with_capacity(24);

    args.push("-name".into());
    args.push(id.to_string());

    args.push("-machine".into());
    args.push(if spec.kvm {
        "q35,accel=kvm".into()
    } else {
        "q35,accel=tcg".into()
    });
    if spec.kvm {
        args.push("-enable-kvm".into());
        args.push("-cpu".into());
        args.push("host".into());
    } else {
        args.push("-cpu".into());
        args.push("max".into());
    }
    args.push("-m".into());
    args.push(format!("{}", spec.memory_mib));
    args.push("-smp".into());
    args.push(format!("{}", spec.cpus));
    args.push("-no-reboot".into());

    match spec.display {
        DisplayMode::None => {
            args.push("-display".into());
            args.push("none".into());
            args.push("-serial".into());
            args.push(match &spec.serial {
                SerialMode::Inherit => "mon:stdio".to_string(),
                SerialMode::File(path) => format!("file:{}", path.display()),
            });
        }
        DisplayMode::Window => {
            // Let qemu pick its default front-end (SDL/GTK).
        }
    }

    if let Some(sock) = qmp_socket {
        args.push("-qmp".into());
        args.push(format!("unix:{},server,nowait", sock.display()));
    }

    match &spec.boot {
        BootSource::Disk { path, firmware } => {
            args.push("-drive".into());
            args.push(format!("file={},if=virtio,format=raw", path.display(),));
            if let Some(fw) = firmware {
                args.push("-bios".into());
                args.push(fw.display().to_string());
            }
        }
        BootSource::DirectKernel {
            kernel,
            initrd,
            cmdline,
        } => {
            args.push("-kernel".into());
            args.push(kernel.display().to_string());
            args.push("-initrd".into());
            args.push(initrd.display().to_string());
            args.push("-append".into());
            args.push(cmdline.clone());
        }
    }

    // virtio-9p shares (-virtfs). The guest mounts each by its tag; the
    // mapped-xattr security model stores guest uid/gid as xattrs so a
    // staging tree round-trips ownership without host root.
    for (i, share) in spec.shares.iter().enumerate() {
        args.push("-virtfs".into());
        args.push(format!(
            "local,path={},mount_tag={},security_model=mapped-xattr,id=umf9p{i}",
            share.host_path.display(),
            share.mount_tag,
        ));
    }

    // User-mode networking. One -netdev with all hostfwd specs collapsed
    // into the same comma-list; virtio-net-pci attaches it to the guest.
    let mut netdev = String::from("user,id=net0");
    for pf in &spec.port_forwards {
        netdev.push_str(&format_hostfwd(*pf));
    }
    args.push("-netdev".into());
    args.push(netdev);
    args.push("-device".into());
    args.push("virtio-net-pci,netdev=net0".into());

    args
}

fn format_hostfwd(pf: PortForward) -> String {
    let proto = if pf.tcp { "tcp" } else { "udp" };
    format!(
        ",hostfwd={proto}::{host}-:{guest}",
        host = pf.host_port,
        guest = pf.guest_port,
    )
}

/// Convenience helper for callers that want a string vector instead of
/// the array form. Equivalent to `build_qemu_args(spec, None, "umf-vmm")`
/// — used by host-side preflight tools that want to *display* what
/// would be spawned without actually spawning.
#[must_use]
pub fn render_qemu_args(spec: &VmSpec) -> Vec<String> {
    build_qemu_args(spec, None, "umf-vmm-preview")
}

/// Resolve the path qemu would record for the QMP socket given a
/// specific tempdir — used by integration tests that own the tempdir.
#[must_use]
pub fn qmp_socket_in(dir: &Path) -> PathBuf {
    dir.join("qmp.sock")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn base_spec() -> VmSpec {
        VmSpec::from_disk(PathBuf::from("/tmp/fake-disk.img"))
    }

    #[test]
    fn disk_boot_passes_drive_with_virtio() {
        let args = build_qemu_args(&base_spec(), None, "test");
        let drive_idx = args.iter().position(|a| a == "-drive").expect("`-drive`");
        let drive_val = &args[drive_idx + 1];
        assert!(drive_val.contains("file=/tmp/fake-disk.img"));
        assert!(drive_val.contains("if=virtio"));
        assert!(drive_val.contains("format=raw"));
    }

    #[test]
    fn kvm_flag_emits_enable_kvm_and_cpu_host() {
        let args = build_qemu_args(&base_spec(), None, "test");
        assert!(args.iter().any(|a| a == "-enable-kvm"));
        let cpu_idx = args.iter().position(|a| a == "-cpu").expect("`-cpu`");
        assert_eq!(args[cpu_idx + 1], "host");
    }

    #[test]
    fn no_kvm_falls_back_to_cpu_max() {
        let mut spec = base_spec();
        spec.kvm = false;
        let args = build_qemu_args(&spec, None, "test");
        assert!(!args.iter().any(|a| a == "-enable-kvm"));
        let cpu_idx = args.iter().position(|a| a == "-cpu").expect("`-cpu`");
        assert_eq!(args[cpu_idx + 1], "max");
    }

    #[test]
    fn headless_uses_serial_mon_stdio() {
        let args = build_qemu_args(&base_spec(), None, "test");
        let display_idx = args.iter().position(|a| a == "-display").expect("display");
        assert_eq!(args[display_idx + 1], "none");
        let serial_idx = args.iter().position(|a| a == "-serial").expect("serial");
        assert_eq!(args[serial_idx + 1], "mon:stdio");
    }

    #[test]
    fn graphical_mode_omits_display_and_serial() {
        let mut spec = base_spec();
        spec.display = DisplayMode::Window;
        let args = build_qemu_args(&spec, None, "test");
        assert!(!args.iter().any(|a| a == "-display"));
        assert!(!args.iter().any(|a| a == "-serial"));
    }

    #[test]
    fn qmp_socket_emits_unix_server_nowait() {
        let sock = PathBuf::from("/tmp/qmp.sock");
        let args = build_qemu_args(&base_spec(), Some(&sock), "test");
        let qmp_idx = args.iter().position(|a| a == "-qmp").expect("`-qmp`");
        assert_eq!(args[qmp_idx + 1], "unix:/tmp/qmp.sock,server,nowait");
    }

    #[test]
    fn no_qmp_socket_means_no_qmp_arg() {
        let args = build_qemu_args(&base_spec(), None, "test");
        assert!(!args.iter().any(|a| a == "-qmp"));
    }

    #[test]
    fn port_forward_becomes_netdev_hostfwd() {
        let mut spec = base_spec();
        spec.port_forwards = vec![
            PortForward {
                host_port: 8080,
                guest_port: 80,
                tcp: true,
            },
            PortForward {
                host_port: 5353,
                guest_port: 53,
                tcp: false,
            },
        ];
        let args = build_qemu_args(&spec, None, "test");
        let netdev_idx = args.iter().position(|a| a == "-netdev").expect("netdev");
        let netdev_val = &args[netdev_idx + 1];
        assert!(netdev_val.contains("user,id=net0"));
        assert!(netdev_val.contains("hostfwd=tcp::8080-:80"));
        assert!(netdev_val.contains("hostfwd=udp::5353-:53"));
    }

    #[test]
    fn direct_kernel_boot_uses_kernel_initrd_append() {
        let spec = VmSpec {
            boot: BootSource::DirectKernel {
                kernel: PathBuf::from("/k/vmlinuz"),
                initrd: PathBuf::from("/k/initrd.img"),
                cmdline: "console=ttyS0 quiet".to_string(),
            },
            ..base_spec()
        };
        let args = build_qemu_args(&spec, None, "test");
        let kernel_idx = args.iter().position(|a| a == "-kernel").expect("`-kernel`");
        assert_eq!(args[kernel_idx + 1], "/k/vmlinuz");
        let initrd_idx = args.iter().position(|a| a == "-initrd").expect("`-initrd`");
        assert_eq!(args[initrd_idx + 1], "/k/initrd.img");
        let append_idx = args.iter().position(|a| a == "-append").expect("`-append`");
        assert_eq!(args[append_idx + 1], "console=ttyS0 quiet");
        // Disk boot's `-drive` must not appear.
        assert!(!args.iter().any(|a| a == "-drive"));
    }

    #[test]
    fn run_micro_vm_emits_9p_share_and_file_serial() {
        let spec = VmSpec {
            boot: BootSource::DirectKernel {
                kernel: PathBuf::from("/k/vmlinuz"),
                initrd: PathBuf::from("/k/initrd.img"),
                cmdline: "console=ttyS0 quiet panic=1".to_string(),
            },
            shares: vec![crate::runtime::NinePShare {
                host_path: PathBuf::from("/var/staging"),
                mount_tag: "umfstage".to_string(),
            }],
            serial: SerialMode::File(PathBuf::from("/tmp/serial.log")),
            ..base_spec()
        };
        let args = build_qemu_args(&spec, None, "test");
        let joined = args.join(" ");
        // 9p share: the tag the guest mounts by + the mapped-xattr model the
        // staging round-trip depends on (must match the build's expectation).
        assert!(joined.contains("mount_tag=umfstage"), "{joined}");
        assert!(joined.contains("path=/var/staging"), "{joined}");
        assert!(joined.contains("security_model=mapped-xattr"), "{joined}");
        // Serial captured to a file, not multiplexed onto stdio.
        let serial_idx = args.iter().position(|a| a == "-serial").expect("-serial");
        assert_eq!(args[serial_idx + 1], "file:/tmp/serial.log");
        assert!(!joined.contains("mon:stdio"), "{joined}");
        // Still a direct-kernel boot with outbound user-net.
        assert!(joined.contains("-kernel /k/vmlinuz"), "{joined}");
        assert!(joined.contains("virtio-net-pci,netdev=net0"), "{joined}");
    }

    #[test]
    fn firmware_override_emits_bios_arg() {
        let spec = VmSpec {
            boot: BootSource::Disk {
                path: PathBuf::from("/disk.raw"),
                firmware: Some(PathBuf::from("/firmware/OVMF.fd")),
            },
            ..base_spec()
        };
        let args = build_qemu_args(&spec, None, "test");
        let bios_idx = args.iter().position(|a| a == "-bios").expect("`-bios`");
        assert_eq!(args[bios_idx + 1], "/firmware/OVMF.fd");
    }

    #[test]
    fn id_lands_in_name_arg() {
        let args = build_qemu_args(&base_spec(), None, "my-vm-id");
        let name_idx = args.iter().position(|a| a == "-name").expect("`-name`");
        assert_eq!(args[name_idx + 1], "my-vm-id");
    }
}
