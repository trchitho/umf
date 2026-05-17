//! UMF abstract syntax tree.
//!
//! Owned by `umf-core` rather than `umf-parser` so that `umf-builder` can
//! consume ASTs without depending on `umf-parser` — the parser, future
//! linters, and a future LSP server all produce this same shape.
//!
//! Structure:
//! - [`Ast`] — top-level: a list of [`Stage`]s
//! - [`Stage`] — one stage of a multi-stage build (FROM + directives)
//! - [`Directive`] — enum, one variant per v0.1 directive
//! - [`Span`] / [`Spanned`] — byte-offset source tracking for diagnostics

pub mod directive;
pub mod span;
pub mod tree;

pub use directive::{
    Add, Arg, Bootloader, BootloaderKind, Directive, Disable, Enable, Entrypoint, EntrypointInit,
    Env, Expose, ExposeProtocol, Firmware, FirmwareKind, Hostname, Initrd, InitrdGenerator, Kernel,
    KernelSource, Label, Locale, Rootfs, RootfsSource, Run, RunCommand, RunMount, RunMountKind,
    Shell, ShellKind, Timezone, User, Workdir,
};
pub use span::{Span, Spanned};
pub use tree::{Ast, FromArg, FromSource, Stage};
