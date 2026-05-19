//! Per-directive AST nodes.
//!
//! All current spec directives, grouped:
//! - **Metadata** — [`Label`], [`Env`], [`Arg`]
//! - **Boot chain** — [`Firmware`], [`Bootloader`], [`Rootfs`], [`Kernel`], [`Initrd`]
//! - **Build steps** — [`Shell`], [`User`], [`Workdir`], [`Run`], [`Add`]
//! - **Runtime config** — [`Entrypoint`], [`Expose`], [`Enable`], [`Disable`],
//!   [`Hostname`], [`Locale`], [`Timezone`]
//!
//! `FROM` is captured separately on [`super::Stage`] rather than as a variant
//! here — it's structural, not a peer of the others.

use super::{Span, Spanned};

/// All current spec directives. Each variant carries its parsed arguments and source span.
///
/// See the module-level documentation for the grouping.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Directive {
    /// `LABEL <key>=<value>`.
    Label(Label),
    /// `ENV <key>=<value>`.
    Env(Env),
    /// `ARG <name>[=<default>]`.
    Arg(Arg),
    /// `FIRMWARE <kind>`.
    Firmware(Firmware),
    /// `BOOTLOADER <kind>`.
    Bootloader(Bootloader),
    /// `ROOTFS <ref>`.
    Rootfs(Rootfs),
    /// `KERNEL <ref>`.
    Kernel(Kernel),
    /// `INITRD <gen>`.
    Initrd(Initrd),
    /// `SHELL <kind>`.
    Shell(Shell),
    /// `USER <name>`.
    User(User),
    /// `WORKDIR <path>`.
    Workdir(Workdir),
    /// `RUN <cmd>`.
    Run(Run),
    /// `ADD <src> <dst>`.
    Add(Add),
    /// `ENTRYPOINT <init>`.
    Entrypoint(Entrypoint),
    /// `EXPOSE <port>/<proto>`.
    Expose(Expose),
    /// `ENABLE <service>`.
    Enable(Enable),
    /// `DISABLE <service>`.
    Disable(Disable),
    /// `HOSTNAME <name>`.
    Hostname(Hostname),
    /// `LOCALE <locale>`.
    Locale(Locale),
    /// `TIMEZONE <tz>`.
    Timezone(Timezone),
}

impl Directive {
    /// Source span covering the entire directive.
    pub const fn span(&self) -> Span {
        match self {
            Self::Label(d) => d.span,
            Self::Env(d) => d.span,
            Self::Arg(d) => d.span,
            Self::Firmware(d) => d.span,
            Self::Bootloader(d) => d.span,
            Self::Rootfs(d) => d.span,
            Self::Kernel(d) => d.span,
            Self::Initrd(d) => d.span,
            Self::Shell(d) => d.span,
            Self::User(d) => d.span,
            Self::Workdir(d) => d.span,
            Self::Run(d) => d.span,
            Self::Add(d) => d.span,
            Self::Entrypoint(d) => d.span,
            Self::Expose(d) => d.span,
            Self::Enable(d) => d.span,
            Self::Disable(d) => d.span,
            Self::Hostname(d) => d.span,
            Self::Locale(d) => d.span,
            Self::Timezone(d) => d.span,
        }
    }
}

// === Metadata ===

/// `LABEL <key>=<value>` — OCI manifest metadata; key/value; inheritable.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// Label key (left of `=`).
    pub key: Spanned<String>,
    /// Label value (right of `=`).
    pub value: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `ENV <key>=<value>` — runtime environment variable.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    /// Variable name.
    pub key: Spanned<String>,
    /// Variable value.
    pub value: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `ARG <name>[=<default>]` — build-time-only variable; not kept in the image.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
    /// Argument name.
    pub name: Spanned<String>,
    /// Optional default value (absent ⇒ required to be supplied at build time).
    pub default: Option<Spanned<String>>,
    /// Source span of the full directive.
    pub span: Span,
}

// === Boot chain ===

/// `FIRMWARE <kind>` — L0 boot partition selector. UEFI-only.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Firmware {
    /// Firmware kind.
    pub kind: FirmwareKind,
    /// Source span of the full directive.
    pub span: Span,
}

/// Firmware variant.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FirmwareKind {
    /// `FIRMWARE uefi` — UEFI without Secure Boot.
    Uefi,
    /// `FIRMWARE uefi-secure` — UEFI with Secure Boot.
    UefiSecure,
}

/// `BOOTLOADER <kind>` — installs the chosen bootloader onto the L0 boot partition.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bootloader {
    /// Bootloader kind.
    pub kind: BootloaderKind,
    /// Source span of the full directive.
    pub span: Span,
}

/// Bootloader variant.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BootloaderKind {
    /// `BOOTLOADER grub`.
    Grub,
    /// `BOOTLOADER systemd-boot`.
    SystemdBoot,
    /// `BOOTLOADER none` — no bootloader.
    None,
}

/// `ROOTFS <distribution>:<release>` or `ROOTFS none` — L1 base userland.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rootfs {
    /// Rootfs source.
    pub source: RootfsSource,
    /// Source span of the full directive.
    pub span: Span,
}

/// What ROOTFS resolves to.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RootfsSource {
    /// `ROOTFS <distribution>:<release>` or `ROOTFS <name>:<version>`.
    Reference(Spanned<String>),
    /// `ROOTFS none` — no userland (useful for unikernel target).
    None,
}

/// `KERNEL <name>:<release>` or `KERNEL none` — kernel artifact reference.
///
/// The mode (producer vs consumer) is determined by L0 introspection at
/// build time, not by this AST node — see `docs/specification.md`
/// (L0 Introspection).
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kernel {
    /// Kernel source.
    pub source: KernelSource,
    /// Source span of the full directive.
    pub span: Span,
}

/// What KERNEL resolves to.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum KernelSource {
    /// `KERNEL linux:<release>` or `KERNEL <name>:<release>`.
    Reference(Spanned<String>),
    /// `KERNEL none` — no kernel (container target).
    None,
}

/// `INITRD <generator>` — initramfs generation. Always L3 (after KERNEL + ROOTFS).
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Initrd {
    /// Initramfs generator.
    pub generator: InitrdGenerator,
    /// Source span of the full directive.
    pub span: Span,
}

/// Initramfs generator.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InitrdGenerator {
    /// `INITRD auto` — pick a generator based on the ROOTFS distribution.
    Auto,
    /// `INITRD dracut`.
    Dracut,
    /// `INITRD mkinitramfs`.
    Mkinitramfs,
    /// `INITRD none` — no initramfs.
    None,
}

// === Build steps ===

/// `SHELL <kind>` — selects which shell runs subsequent RUN directives.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shell {
    /// Shell kind.
    pub kind: ShellKind,
    /// Source span of the full directive.
    pub span: Span,
}

/// Shell variant.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellKind {
    /// `SHELL bash`.
    Bash,
    /// `SHELL sh`.
    Sh,
    /// `SHELL powershell`.
    Powershell,
    /// `SHELL none`.
    None,
}

/// `USER <username>` — switch execution context.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    /// Username to switch to.
    pub name: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `WORKDIR <path>` — set the working directory for subsequent steps.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workdir {
    /// Working directory path.
    pub path: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `RUN <cmd>` (or `RUN ["a", "b", ...]`) — execute in the build environment.
///
/// In VM mode the environment is a micro-VM booted from the current layer
/// state; in container-target mode it's a container.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// The command to execute.
    pub command: RunCommand,
    /// Optional `--mount=...` options (e.g. `type=secret`).
    pub mounts: Vec<RunMount>,
    /// Source span of the full directive.
    pub span: Span,
}

/// Form of a RUN command.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunCommand {
    /// Shell form: `RUN <command-string>`.
    Shell(Spanned<String>),
    /// Exec form: `RUN ["<arg0>", "<arg1>", ...]`.
    Exec(Vec<Spanned<String>>),
}

/// A `--mount=...` option on a `RUN` directive.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunMount {
    /// Mount kind.
    pub kind: RunMountKind,
    /// Source span of the full `--mount=...` option.
    pub span: Span,
}

/// Kind of `RUN --mount`.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RunMountKind {
    /// `RUN --mount=type=secret,id=<id>,target=<path>` — secret mount,
    /// scoped to this RUN, never persisted in the layer.
    Secret {
        /// Secret identifier (matches `--secret id=<id>` on the CLI).
        id: Spanned<String>,
        /// Optional target path inside the container (defaults to
        /// `/run/secrets/<id>` when omitted).
        target: Option<Spanned<String>>,
    },
}

/// `ADD <source> <destination>` — copy into the image.
///
/// Merges Docker's COPY and ADD. Source may be a local path, URL, or archive
/// (auto-extracted). `--from=<stage>` pulls from a prior stage in a multi-stage
/// build.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Add {
    /// Source path / URL / stage-relative path.
    pub source: Spanned<String>,
    /// Destination path inside the image.
    pub destination: Spanned<String>,
    /// Optional `--from=<stage-name>` for multi-stage cross-stage copy.
    pub from: Option<Spanned<String>>,
    /// Source span of the full directive.
    pub span: Span,
}

// === Runtime config ===

/// `ENTRYPOINT <init>` — selects PID 1 / init system.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entrypoint {
    /// Init system selector.
    pub init: EntrypointInit,
    /// Source span of the full directive.
    pub span: Span,
}

/// Init system selector.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntrypointInit {
    /// `ENTRYPOINT systemd` — full systemd init.
    Systemd,
    /// `ENTRYPOINT openrc` — OpenRC init.
    OpenRc,
    /// `ENTRYPOINT binary` — direct binary execution, no init (unikernel target).
    Binary,
    /// `ENTRYPOINT none` — no init; runtime supplies PID 1 (container target).
    None,
}

/// `EXPOSE <port>/<protocol>` — emit an nftables ACCEPT rule.
///
/// Default policy is **block all** — only explicitly exposed ports are
/// reachable. This is *not* Docker's metadata-only EXPOSE.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expose {
    /// Port number.
    pub port: u16,
    /// Transport protocol.
    pub protocol: ExposeProtocol,
    /// Source span of the full directive.
    pub span: Span,
}

/// Transport protocol for an EXPOSE directive.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExposeProtocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

/// `ENABLE <service>` — enable an init system unit at boot.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enable {
    /// Service unit name.
    pub service: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `DISABLE <service>` — disable an init system unit at boot.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disable {
    /// Service unit name.
    pub service: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `HOSTNAME <hostname>` — set the system hostname.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hostname {
    /// Hostname value.
    pub hostname: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `LOCALE <locale>` — set the system locale.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locale {
    /// Locale value (e.g. `en_US.UTF-8`).
    pub locale: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `TIMEZONE <timezone>` — set the system timezone.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timezone {
    /// Timezone (e.g. `Europe/Paris`).
    pub timezone: Spanned<String>,
    /// Source span of the full directive.
    pub span: Span,
}
