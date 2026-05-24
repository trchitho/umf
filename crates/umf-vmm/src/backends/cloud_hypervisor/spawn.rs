//! The one and only `Command::new("cloud-hypervisor")` in `umf-vmm`.
//!
//! Spawns the daemon with `--api-socket path=<sock>`; everything that
//! controls the VM after that goes through `cloud-hypervisor-client`'s
//! typed REST API (see [`super::mod`]).

use std::path::PathBuf;
use std::process::Stdio;

use tempfile::TempDir;
use tokio::process::Command;
use tracing::debug;

use crate::error::VmError;
use crate::handle::VmHandle;
use crate::runtime::VmSpec;

/// Spawn `cloud-hypervisor --api-socket path=<sock>` and return a
/// handle carrying both the child process and the socket path.
///
/// The actual VM configuration (`PUT /vm.create`) happens later through
/// the REST client — the daemon comes up with no VM at all, ready to
/// accept commands. That mirrors how cloud-hypervisor is intended to
/// be operated and keeps the spawn step minimal.
pub async fn spawn_cloud_hypervisor(binary: &str, spec: &VmSpec) -> Result<VmHandle, VmError> {
    crate::backends::common::validate_spec_inputs(spec)?;

    // The socket lives in a per-VM tempdir so concurrent invocations
    // don't trip over each other.
    let dir = TempDir::new()?;
    let socket_path = dir.path().join("ch-api.sock");

    let id = format!("umf-vmm-ch-{}", std::process::id());
    let args = vec![
        "--api-socket".to_string(),
        format!("path={}", socket_path.display()),
    ];
    debug!(?args, "umf-vmm: cloud-hypervisor argv");

    let mut cmd = Command::new(binary);
    cmd.args(&args);
    cmd.stdin(Stdio::null());
    // Inherit (don't pipe) the child's stdout/stderr. Nothing in this crate
    // drains those pipes, so a piped-but-undrained fd would fill the OS pipe
    // buffer and stall the daemon once it has logged enough. Inheriting
    // forwards cloud-hypervisor's diagnostics straight to the caller.
    cmd.stdout(Stdio::inherit());
    cmd.stderr(Stdio::inherit());
    // Kill the daemon if its handle is dropped, so we never orphan a
    // cloud-hypervisor process on the host.
    cmd.kill_on_drop(true);

    let child = cmd.spawn().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            VmError::BinaryNotFound(binary.to_string())
        } else {
            VmError::Io(err)
        }
    })?;

    // Leak the tempdir: the API socket needs to outlive this function.
    // Cleanup is delegated to OS reclaim on process exit (the same shape
    // the qemu backend uses for its QMP socket).
    let _ = dir.keep();

    Ok(VmHandle {
        child: Some(child),
        control_socket: Some(socket_path),
        id,
    })
}

/// Pure-helper rendering of the cloud-hypervisor argv for a given
/// socket path. Symmetric with the qemu backend's `render_qemu_args`
/// — useful for preflight display tooling.
#[must_use]
pub fn render_ch_args(socket: &std::path::Path) -> Vec<String> {
    vec![
        "--api-socket".to_string(),
        format!("path={}", socket.display()),
    ]
}

/// Resolve the socket path that [`spawn_cloud_hypervisor`] would use
/// inside a caller-owned tempdir — for tests that want a deterministic
/// location.
#[must_use]
pub fn api_socket_in(dir: &std::path::Path) -> PathBuf {
    dir.join("ch-api.sock")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn render_emits_api_socket_path() {
        let sock = std::path::Path::new("/tmp/ch.sock");
        let args = render_ch_args(sock);
        assert_eq!(args, vec!["--api-socket", "path=/tmp/ch.sock"]);
    }

    #[test]
    fn socket_path_lives_inside_caller_dir() {
        let p = api_socket_in(std::path::Path::new("/var/run/test"));
        assert_eq!(p, std::path::PathBuf::from("/var/run/test/ch-api.sock"));
    }
}
