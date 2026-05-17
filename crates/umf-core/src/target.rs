//! The four UMF build targets.
//!
//! The target is **inferred** from a build's directive set, never declared.
//! This enum names the four possibilities for use in resolution and dispatch.

/// One of UMF's four build targets.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    /// Bootable VM disk image (UEFI + GPT/ESP).
    Vm,
    /// `bootc`-shaped OCI image (kernel + initrd baked in, boots as an OCI container).
    Bootc,
    /// Unikernel — `ENTRYPOINT binary` selects no init system.
    Unikernel,
    /// OCI container — the degenerate case (no boot chain).
    Container,
}
