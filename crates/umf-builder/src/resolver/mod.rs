//! Component resolution: `registry → local cache → source build`.
//!
//! Applies uniformly to every OCI reference (FROM, BOOTLOADER, ROOTFS).
//! Sovereignty-first: an air-gapped node must be able to produce any artifact
//! from source alone — registries and caches are accelerators, never
//! preconditions.
//!
//! This module exposes:
//!
//! * [`resolve_bootloader`] — picks a UEFI bootloader binary.
//! * [`resolve_rootfs`] — picks a rootfs OCI image. The ref shape is the
//!   ordinary OCI reference form (`alpine:3.21.0`, `debian:bookworm`,
//!   `myorg/curated-rootfs:1.0`); resolution flows through the
//!   standard OCI distribution pipeline, not any per-distro special
//!   case.
//! * [`resolve_from_kernel`] — picks the kernel artifact a VM build's
//!   `FROM` references. Same OCI pull pipeline as rootfs, plus an
//!   `org.imagilux.umf.type=kernel` label check on the resolved artifact.
//!
//! Initramfs assembly happens in [`crate::initrd`], not here — it operates
//! on the staged kernel binaries rather than on a network-resolved artifact.
//!
//! The three resolvers are near-parallel but each keeps its own
//! `try_*_registry` / `read_*_from_cache` helpers: they differ in error type
//! and in the post-pull introspection step (bootloader and FROM-kernel verify
//! an `org.imagilux.umf.type` label; rootfs does not). They are deliberately
//! kept separate rather than merged behind a generic — pure code-motion, no
//! de-duplication.

mod bootloader;
mod from_kernel;
mod rootfs;

pub use bootloader::{
    BootloaderArtifact, BootloaderResolveError, BootloaderSource, resolve_bootloader,
};
pub use from_kernel::{
    FromKernelArtifact, FromKernelProvenance, FromKernelResolveError, resolve_from_kernel,
};
pub use rootfs::{RootfsArtifact, RootfsProvenance, RootfsResolveError, resolve_rootfs};
