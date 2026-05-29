//! AST validation + directive extraction for the bootable target.
//!
//! Pulls the single build [`Stage`] out of the AST, enforces the bootable-build
//! preconditions (single stage, `FROM` is a reference — the builder confirms it
//! resolves to a kernel artifact via L0 introspection), and extracts the
//! directives [`build_vm`](super::build_vm) consumes (BOOTLOADER, ROOTFS,
//! ENTRYPOINT). [`check_unwired_directives`] rejects directives not yet wired
//! into the bootable target.

use umf_core::ast::{
    Ast, BootloaderKind, Directive, EntrypointInit, FromSource, RootfsSource, Stage,
};

use super::DiskBuildError;

pub(super) fn validate_ast_for_vm(ast: &Ast) -> Result<&Stage, DiskBuildError> {
    if ast.stages.is_empty() {
        return Err(DiskBuildError::EmptyAst);
    }
    if ast.stages.len() > 1 {
        return Err(DiskBuildError::MultiStageNotSupported(ast.stages.len()));
    }
    let stage = &ast.stages[0];
    match &stage.from.source {
        FromSource::Reference(_) => Ok(stage),
        FromSource::Scratch => Err(DiskBuildError::VmRequiresKernelFromRef),
    }
}

pub(super) fn pick_bootloader(stage: &Stage) -> BootloaderKind {
    for directive in &stage.directives {
        if let Directive::Bootloader(b) = directive {
            return b.kind.clone();
        }
    }
    // Spec default — see specification.md BOOTLOADER section.
    BootloaderKind::SystemdBoot
}

/// Pull the `ROOTFS <distribution>:<release>` directive out of the stage.
///
/// Returns `Some(reference)` for `ROOTFS <ref>`, and `None` for either an
/// absent directive or the explicit `ROOTFS none` value (both mean "no L1
/// userland", e.g. appliance builds).
pub(super) fn pick_rootfs(stage: &Stage) -> Option<&str> {
    for directive in &stage.directives {
        if let Directive::Rootfs(r) = directive {
            return match &r.source {
                RootfsSource::Reference(spanned) => Some(spanned.value.as_str()),
                RootfsSource::None => None,
            };
        }
    }
    None
}

/// Pull the `ENTRYPOINT <init>` directive out of the stage.
pub(super) fn pick_entrypoint(stage: &Stage) -> Option<&EntrypointInit> {
    for directive in &stage.directives {
        if let Directive::Entrypoint(e) = directive {
            return Some(&e.init);
        }
    }
    None
}

pub(super) fn check_unwired_directives(stage: &Stage) -> Result<(), DiskBuildError> {
    for directive in &stage.directives {
        match directive {
            // Already handled or harmless metadata.
            Directive::Bootloader(_)
            | Directive::Rootfs(_)
            | Directive::Label(_)
            | Directive::Env(_)
            | Directive::Arg(_)
            | Directive::Entrypoint(_)
            | Directive::Expose(_)
            | Directive::Enable(_)
            | Directive::Disable(_)
            | Directive::Hostname(_)
            | Directive::Locale(_)
            | Directive::Timezone(_) => {}

            Directive::Run(_) => {}
            Directive::Add(_)
            | Directive::Shell(_)
            | Directive::User(_)
            | Directive::Workdir(_) => {
                return Err(DiskBuildError::DirectiveNotWired {
                    directive: directive_name(directive),
                    hint: "lands in a follow-up — ADD / SHELL / USER / WORKDIR are not yet wired into the bootable target",
                });
            }
        }
    }
    Ok(())
}

fn directive_name(d: &Directive) -> &'static str {
    match d {
        Directive::Label(_) => "LABEL",
        Directive::Env(_) => "ENV",
        Directive::Arg(_) => "ARG",
        Directive::Bootloader(_) => "BOOTLOADER",
        Directive::Rootfs(_) => "ROOTFS",
        Directive::Shell(_) => "SHELL",
        Directive::User(_) => "USER",
        Directive::Workdir(_) => "WORKDIR",
        Directive::Run(_) => "RUN",
        Directive::Add(_) => "ADD",
        Directive::Entrypoint(_) => "ENTRYPOINT",
        Directive::Expose(_) => "EXPOSE",
        Directive::Enable(_) => "ENABLE",
        Directive::Disable(_) => "DISABLE",
        Directive::Hostname(_) => "HOSTNAME",
        Directive::Locale(_) => "LOCALE",
        Directive::Timezone(_) => "TIMEZONE",
    }
}
