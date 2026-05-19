//! L0 (FROM) artifact kinds and the target shape they imply.
//!
//! "L0" is the image at the bottom of the FROM chain — the image a build
//! starts from. Its shape determines the legal directive set, the RUN
//! execution backend, and the producer-vs-consumer mode of `KERNEL`.
//!
//! This module is **pure types** — no IO. The matching IO path lives in
//! `umf_builder::introspect`, which reads a manifest's config blob and maps
//! the [`crate::label::TYPE`] value to an [`L0Kind`] via
//! [`L0Kind::from_label`].

use core::fmt;

use crate::target::Target;

/// Identified shape of an L0 artifact.
///
/// Maps the documented `org.imagilux.umf.type` label values to typed variants,
/// plus [`Scratch`](Self::Scratch) for `FROM scratch` and
/// [`Unknown`](Self::Unknown) for forward-compatibility with future label
/// values we haven't taught the builder about yet.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum L0Kind {
    /// `FROM scratch` — no L0 image. Full boot chain unlocked.
    ///
    /// Never returned by introspection — there is no image to introspect.
    /// Constructed directly via [`Self::Scratch`] when the AST's `FROM`
    /// resolves to the `scratch` sentinel.
    Scratch,

    /// `container` — rootfs-only OCI image, the degenerate case.
    ///
    /// Container-shaped L0s unlock the kernel producer mode of `KERNEL`
    /// (compile + emit a kernel artifact) and route `RUN` to a container
    /// backend rather than a micro-VM.
    Container,

    /// `vm` — pre-built bootable VM disk image.
    ///
    /// Re-declaring `FIRMWARE`, `BOOTLOADER`, `KERNEL`, or `INITRD` against a
    /// VM-shaped L0 is rejected — those layers are already baked in.
    Vm,

    /// `bootc` — bootc-shaped OCI image (kernel + initrd baked, boots as a
    /// container). Same boot-chain constraints as [`Self::Vm`].
    Bootc,

    /// `unikernel` — exec-only artifact, `ENTRYPOINT binary` semantics.
    ///
    /// Very constrained directive set. Rare as an L0; mostly used when
    /// layering on top of an existing unikernel image.
    Unikernel,

    /// `kernel-build-env` — container-shaped build environment carrying
    /// gcc / make / kernel headers.
    ///
    /// The implicit precondition for `KERNEL` producer mode: a build whose
    /// `FROM` resolves to a [`KernelBuildEnv`](Self::KernelBuildEnv) and that
    /// declares a `KERNEL` directive emits a kernel artifact.
    KernelBuildEnv,

    /// A component payload — kernel / rootfs / bootloader / firmware / initrd.
    ///
    /// Component payloads are **not valid as `FROM`** — they are consumed
    /// *by* their respective directives (the `KERNEL` directive resolves a
    /// [`Payload::Kernel`], etc.), not used as starting points.
    Payload(Payload),

    /// Label present but value unrecognised.
    ///
    /// Preserved verbatim so callers can emit accurate diagnostics or apply
    /// policy without losing the source string.
    Unknown(String),
}

/// The kind of component payload a non-startable L0 represents.
///
/// Each variant corresponds to one of the boot-chain directives that consumes
/// the payload (the `KERNEL` directive consumes a [`Self::Kernel`] payload,
/// the `BOOTLOADER` directive consumes a [`Self::Bootloader`] payload, and so
/// on).
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Payload {
    /// `kernel` — kernel artifact emitted by a kernel producer build.
    Kernel,
    /// `rootfs` — distro-specific base userland.
    Rootfs,
    /// `bootloader` — bootloader artifact (shim, GRUB, systemd-boot, …).
    Bootloader,
    /// `firmware` — UEFI firmware blob (typically OVMF / EDK II).
    Firmware,
    /// `initrd` — initial ramdisk.
    Initrd,
}

/// Where an [`L0Kind`] was determined from.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum L0Source {
    /// The `org.imagilux.umf.type` label was present and recognised.
    Label,
    /// No label was present; kind derived from manifest structure.
    Inferred,
}

impl L0Kind {
    /// Parse an `org.imagilux.umf.type` label value.
    ///
    /// Unrecognised values are preserved as [`Self::Unknown`] rather than
    /// rejected — the builder may still apply policy, and surfacing the raw
    /// value yields better diagnostics.
    pub fn from_label(value: &str) -> Self {
        match value {
            "container" => Self::Container,
            "vm" => Self::Vm,
            "bootc" => Self::Bootc,
            "unikernel" => Self::Unikernel,
            "kernel-build-env" => Self::KernelBuildEnv,
            "kernel" => Self::Payload(Payload::Kernel),
            "rootfs" => Self::Payload(Payload::Rootfs),
            "bootloader" => Self::Payload(Payload::Bootloader),
            "firmware" => Self::Payload(Payload::Firmware),
            "initrd" => Self::Payload(Payload::Initrd),
            other => Self::Unknown(other.to_string()),
        }
    }

    /// `true` if this kind is a component payload — payloads cannot be used
    /// as `FROM`.
    pub fn is_payload(&self) -> bool {
        matches!(self, Self::Payload(_))
    }

    /// `true` if this kind is a legal `FROM` starting point.
    ///
    /// Payloads and unrecognised values are not; everything else is.
    pub fn is_valid_from(&self) -> bool {
        !matches!(self, Self::Payload(_) | Self::Unknown(_))
    }

    /// The build target this L0 implies when used as `FROM`, if any.
    ///
    /// Returns `None` for [`Self::Scratch`] (target is derived from the
    /// build's own directives, not the L0) and for payloads / unknowns
    /// (those aren't valid `FROM`s).
    pub fn implied_target(&self) -> Option<Target> {
        match self {
            Self::Container | Self::KernelBuildEnv => Some(Target::Container),
            Self::Vm => Some(Target::Vm),
            Self::Bootc => Some(Target::Bootc),
            Self::Unikernel => Some(Target::Unikernel),
            Self::Scratch | Self::Payload(_) | Self::Unknown(_) => None,
        }
    }
}

impl fmt::Display for L0Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scratch => f.write_str("scratch"),
            Self::Container => f.write_str("container"),
            Self::Vm => f.write_str("vm"),
            Self::Bootc => f.write_str("bootc"),
            Self::Unikernel => f.write_str("unikernel"),
            Self::KernelBuildEnv => f.write_str("kernel-build-env"),
            Self::Payload(p) => p.fmt(f),
            Self::Unknown(s) => f.write_str(s),
        }
    }
}

impl fmt::Display for Payload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Kernel => "kernel",
            Self::Rootfs => "rootfs",
            Self::Bootloader => "bootloader",
            Self::Firmware => "firmware",
            Self::Initrd => "initrd",
        })
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn from_label_recognises_all_documented_values() {
        assert_eq!(L0Kind::from_label("container"), L0Kind::Container);
        assert_eq!(L0Kind::from_label("vm"), L0Kind::Vm);
        assert_eq!(L0Kind::from_label("bootc"), L0Kind::Bootc);
        assert_eq!(L0Kind::from_label("unikernel"), L0Kind::Unikernel);
        assert_eq!(
            L0Kind::from_label("kernel-build-env"),
            L0Kind::KernelBuildEnv
        );
        assert_eq!(
            L0Kind::from_label("kernel"),
            L0Kind::Payload(Payload::Kernel)
        );
        assert_eq!(
            L0Kind::from_label("rootfs"),
            L0Kind::Payload(Payload::Rootfs)
        );
        assert_eq!(
            L0Kind::from_label("bootloader"),
            L0Kind::Payload(Payload::Bootloader),
        );
        assert_eq!(
            L0Kind::from_label("firmware"),
            L0Kind::Payload(Payload::Firmware),
        );
        assert_eq!(
            L0Kind::from_label("initrd"),
            L0Kind::Payload(Payload::Initrd)
        );
    }

    #[test]
    fn from_label_preserves_unknown_values_verbatim() {
        assert_eq!(
            L0Kind::from_label("future-shape"),
            L0Kind::Unknown("future-shape".to_string()),
        );
        // Case-sensitive — capital `Container` is NOT mapped to the variant.
        assert_eq!(
            L0Kind::from_label("Container"),
            L0Kind::Unknown("Container".to_string()),
        );
    }

    #[test]
    fn is_payload_only_true_for_payload_variants() {
        for kind in payload_variants() {
            assert!(kind.is_payload(), "{kind} should be payload");
        }
        for kind in non_payload_variants() {
            assert!(!kind.is_payload(), "{kind} should not be payload");
        }
    }

    #[test]
    fn is_valid_from_rejects_payloads_and_unknowns() {
        for kind in [
            L0Kind::Scratch,
            L0Kind::Container,
            L0Kind::Vm,
            L0Kind::Bootc,
            L0Kind::Unikernel,
            L0Kind::KernelBuildEnv,
        ] {
            assert!(kind.is_valid_from(), "{kind} should be a valid FROM");
        }
        for kind in payload_variants() {
            assert!(!kind.is_valid_from(), "{kind} should be rejected as FROM");
        }
        assert!(!L0Kind::Unknown("xyz".into()).is_valid_from());
    }

    #[test]
    fn implied_target_maps_correctly() {
        assert_eq!(L0Kind::Container.implied_target(), Some(Target::Container));
        assert_eq!(
            L0Kind::KernelBuildEnv.implied_target(),
            Some(Target::Container),
        );
        assert_eq!(L0Kind::Vm.implied_target(), Some(Target::Vm));
        assert_eq!(L0Kind::Bootc.implied_target(), Some(Target::Bootc));
        assert_eq!(L0Kind::Unikernel.implied_target(), Some(Target::Unikernel));
        assert_eq!(L0Kind::Scratch.implied_target(), None);
        for kind in payload_variants() {
            assert_eq!(kind.implied_target(), None);
        }
        assert_eq!(L0Kind::Unknown("xyz".into()).implied_target(), None);
    }

    #[test]
    fn display_round_trips_through_from_label() {
        for kind in [
            L0Kind::Container,
            L0Kind::Vm,
            L0Kind::Bootc,
            L0Kind::Unikernel,
            L0Kind::KernelBuildEnv,
            L0Kind::Payload(Payload::Kernel),
            L0Kind::Payload(Payload::Rootfs),
            L0Kind::Payload(Payload::Bootloader),
            L0Kind::Payload(Payload::Firmware),
            L0Kind::Payload(Payload::Initrd),
        ] {
            let display = kind.to_string();
            assert_eq!(L0Kind::from_label(&display), kind, "round trip {display}");
        }
    }

    fn payload_variants() -> Vec<L0Kind> {
        vec![
            L0Kind::Payload(Payload::Kernel),
            L0Kind::Payload(Payload::Rootfs),
            L0Kind::Payload(Payload::Bootloader),
            L0Kind::Payload(Payload::Firmware),
            L0Kind::Payload(Payload::Initrd),
        ]
    }

    fn non_payload_variants() -> Vec<L0Kind> {
        vec![
            L0Kind::Scratch,
            L0Kind::Container,
            L0Kind::Vm,
            L0Kind::Bootc,
            L0Kind::Unikernel,
            L0Kind::KernelBuildEnv,
            L0Kind::Unknown("xyz".into()),
        ]
    }
}
