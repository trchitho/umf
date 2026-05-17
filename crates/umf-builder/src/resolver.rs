//! Component resolution: `registry → local cache → source build`.
//!
//! Applies uniformly to every component directive (FROM, KERNEL consumer mode,
//! BOOTLOADER, ROOTFS, FIRMWARE, INITRD). Sovereignty-first: an air-gapped
//! node must be able to produce any artifact from source alone — registries
//! and caches are accelerators, never preconditions.
//!
//! Stub.
