//! Constants for the `org.imagilux.umf.*` OCI label namespace.

/// Root namespace for all UMF-owned OCI labels.
pub const NAMESPACE: &str = "org.imagilux.umf";

/// Label key identifying the UMF artifact shape (`container`, `vm`, `bootc`,
/// `unikernel`, `kernel`, `kernel-build-env`, `rootfs`, `bootloader`,
/// `firmware`, `initrd`).
pub const TYPE: &str = "org.imagilux.umf.type";

/// Label key for the UMF spec version the artifact was produced against.
pub const SPEC_VERSION: &str = "org.imagilux.umf.spec";

/// The UMF spec version this build of the implementation targets.
///
/// Written as the value of the [`SPEC_VERSION`] label when emitting artifacts.
/// Updated whenever the normative spec under `docs/` revises in a way that
/// changes artifact format or directive semantics.
pub const CURRENT_SPEC_VERSION: &str = "0.2";
