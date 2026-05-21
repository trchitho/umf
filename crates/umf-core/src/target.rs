//! The four UMF build targets.
//!
//! The target is **inferred** from a build's directive set, never declared.
//! This enum names the four possibilities for use in resolution and dispatch.

/// One of UMF's four build targets.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// Bootable VM disk image (UEFI + GPT/ESP). FIRMWARE present, ENTRYPOINT
    /// selects an init system (`systemd` or `openrc`).
    Vm,
    /// `bootc`-shaped OCI image (kernel + rootfs + init baked in, boots as an
    /// OCI container — host supplies firmware and bootloader).
    Bootc,
    /// Unikernel — binary executes as PID 1, no init system, no initramfs.
    /// FIRMWARE present, ENTRYPOINT is a binary path.
    Unikernel,
    /// OCI container — the degenerate case (no boot chain).
    Container,
}
