//! Per-directive AST nodes.
//!
//! All current spec directives, grouped:
//! - **Metadata** — [`Label`], [`Env`], [`Arg`]
//! - **Boot chain** — [`Firmware`], [`Bootloader`], [`Rootfs`]
//! - **Build steps** — [`Shell`], [`User`], [`Workdir`], [`Run`], [`Add`]
//! - **Runtime config** — [`Entrypoint`], [`Expose`], [`Enable`], [`Disable`],
//!   [`Hostname`], [`Locale`], [`Timezone`]
//!
//! `FROM` is captured separately on [`super::Stage`] rather than as a variant
//! here — it's structural, not a peer of the others. The kernel is sourced from
//! `FROM` in bootable builds (see the spec's L0 Introspection section); there
//! is no `KERNEL` directive. The initramfs is generated implicitly from
//! `ENTRYPOINT` + `ROOTFS` context at L3; there is no `INITRD` directive.

use super::{Span, Spanned};
use crate::types::{
    EnvVarName, EnvVarValue, HostnameValue, HttpsUrl, IanaTimezone, LabelKey, LabelValue,
    LocaleValue, OciReference, RecipePath, SecretId, ServiceUnitName, Username,
};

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
    pub key: Spanned<LabelKey>,
    /// Label value (right of `=`).
    pub value: Spanned<LabelValue>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `ENV <key>=<value>` — runtime environment variable.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Env {
    /// Variable name.
    pub key: Spanned<EnvVarName>,
    /// Variable value.
    pub value: Spanned<EnvVarValue>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `ARG <name>[=<default>]` — build-time-only variable; not kept in the image.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arg {
    /// Argument name.
    pub name: Spanned<EnvVarName>,
    /// Optional default value (absent ⇒ required to be supplied at build time).
    pub default: Option<Spanned<EnvVarValue>>,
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
    /// `FIRMWARE none` — bare metal. The target hardware's own UEFI firmware
    /// boots the artifact; UMF ships no firmware. Marks a bootable build the
    /// same as `uefi` (presence is what counts); the value records intent
    /// (no VMM firmware is wired at run time — the image is written to a disk).
    None,
    /// `FIRMWARE uefi` — VM. The hypervisor supplies UEFI firmware (e.g. OVMF).
    Uefi,
    /// `FIRMWARE uefi-secure` — UEFI with Secure Boot (VM).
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
    /// `ROOTFS <distribution>:<release>` or `ROOTFS <name>:<version>` —
    /// any OCI distribution-spec reference.
    Reference(Spanned<OciReference>),
    /// `ROOTFS none` — no userland (useful for unikernel target).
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
    pub name: Spanned<Username>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `WORKDIR <path>` — set the working directory for subsequent steps.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workdir {
    /// Working directory path.
    ///
    /// May be absolute or relative (resolved against the previous WORKDIR
    /// by the builder — same rule as the equivalent recipe step). A
    /// trailing `/` is preserved verbatim.
    pub path: Spanned<RecipePath>,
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
        id: Spanned<SecretId>,
        /// Optional target path inside the container (defaults to
        /// `/run/secrets/<id>` when omitted).
        ///
        /// May be absolute or relative (relative is resolved against the
        /// build's current WORKDIR), so the same recipe-path rules as
        /// ADD/WORKDIR apply.
        target: Option<Spanned<RecipePath>>,
    },
}

/// `ADD <source> <destination>` — copy into the image.
///
/// Single source-to-destination copy primitive. Source may be a local path,
/// an HTTP/HTTPS URL (auto-fetched and extracted), or a stage-relative
/// path when paired with `--from=<stage>`. The parser inspects the source
/// string and chooses the appropriate [`AddSource`] variant at parse time.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Add {
    /// Source — discriminated by what the user wrote (URL vs. path).
    pub source: AddSource,
    /// Destination path inside the image.
    ///
    /// May be absolute or relative (relative is resolved against the
    /// current WORKDIR by the builder). A trailing `/` is preserved
    /// verbatim and forces directory semantics on the destination —
    /// `ADD foo /target/` always treats `/target` as a directory, while
    /// `ADD foo /target` may create a file `/target`.
    pub destination: Spanned<RecipePath>,
    /// Optional `--from=<stage-name>` for multi-stage cross-stage copy.
    pub from: Option<Spanned<crate::types::StageName>>,
    /// Source span of the full directive.
    pub span: Span,
}

/// Where an [`Add`] directive's source comes from.
///
/// Discriminated at parse time by inspecting the source string. URL detection
/// is by `http://` / `https://` prefix; everything else is treated as a
/// filesystem path (local when `Add::from` is absent, stage-relative when
/// it is present).
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddSource {
    /// `ADD https://example.com/payload.tar.gz /opt/payload`.
    Url(Spanned<HttpsUrl>),
    /// `ADD ./local /dst` or `ADD /etc/foo /dst` or
    /// `ADD --from=<stage> /usr/bin/myapp /dst`.
    Path(Spanned<String>),
}

impl AddSource {
    /// Source span covering the source argument.
    #[must_use]
    pub const fn span(&self) -> Span {
        match self {
            Self::Url(s) => s.span,
            Self::Path(s) => s.span,
        }
    }

    /// The source as a string slice, regardless of which variant.
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Url(s) => s.value.as_str(),
            Self::Path(s) => s.value.as_str(),
        }
    }
}

// === Runtime config ===

/// `ENTRYPOINT <init>` — selects PID 1.
///
/// Polymorphic per the spec: bare keywords (`systemd`, `openrc`, `none`) select
/// an init system or "no init"; a leading-`/` path or exec form runs a binary
/// as PID 1. The leading-`/` rule is what disambiguates keywords from paths.
///
/// Combined with `FIRMWARE`, ENTRYPOINT also discriminates the target:
/// - `FIRMWARE` + init keyword (`systemd`/`openrc`) → VM
/// - `FIRMWARE` + binary form → unikernel
/// - no `FIRMWARE` + binary form or `none` → container
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entrypoint {
    /// PID 1 selector.
    pub init: EntrypointInit,
    /// Source span of the full directive.
    pub span: Span,
}

/// PID 1 selector for [`Entrypoint`].
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntrypointInit {
    /// `ENTRYPOINT systemd` — full systemd init.
    Systemd,
    /// `ENTRYPOINT openrc` — OpenRC init.
    OpenRc,
    /// `ENTRYPOINT /path/to/bin [args...]` — direct binary execution as PID 1.
    /// Shell form: the parser preserves the value as a single command string;
    /// the builder applies shell-style word splitting at execution time.
    Path(Spanned<String>),
    /// `ENTRYPOINT ["argv0", "argv1", ...]` — direct binary execution as PID 1.
    /// Exec form: argv vector, no shell involvement.
    Exec(Vec<Spanned<String>>),
    /// `ENTRYPOINT none` — no init declared; runtime supplies PID 1 (container target).
    None,
}

impl EntrypointInit {
    /// `true` if this entrypoint selects an init system (`systemd` or `openrc`).
    ///
    /// Used by the builder to decide whether L3 initramfs generation runs.
    pub const fn is_init_system(&self) -> bool {
        matches!(self, Self::Systemd | Self::OpenRc)
    }

    /// `true` if this entrypoint launches a binary directly (unikernel or
    /// container ENTRYPOINT). Returns `false` for init systems and for `None`.
    pub const fn is_binary(&self) -> bool {
        matches!(self, Self::Path(_) | Self::Exec(_))
    }
}

/// `EXPOSE <port>/<protocol>` — emit an nftables ACCEPT rule.
///
/// Default policy is **block all** — only explicitly exposed ports are
/// reachable. EXPOSE emits real nftables rules; it is *not* a metadata-only
/// hint.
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
    pub service: Spanned<ServiceUnitName>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `DISABLE <service>` — disable an init system unit at boot.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disable {
    /// Service unit name.
    pub service: Spanned<ServiceUnitName>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `HOSTNAME <hostname>` — set the system hostname.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hostname {
    /// Hostname value (RFC 1123).
    pub hostname: Spanned<HostnameValue>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `LOCALE <locale>` — set the system locale.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locale {
    /// Locale value (e.g. `en_US.UTF-8`).
    pub locale: Spanned<LocaleValue>,
    /// Source span of the full directive.
    pub span: Span,
}

/// `TIMEZONE <timezone>` — set the system timezone.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Timezone {
    /// Timezone (e.g. `Europe/Paris`).
    pub timezone: Spanned<IanaTimezone>,
    /// Source span of the full directive.
    pub span: Span,
}
