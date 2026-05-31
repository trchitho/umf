//! AST validation + directive extraction for the bootable target.
//!
//! Pulls the single build [`Stage`] out of the AST, enforces the bootable-build
//! preconditions (single stage, `FROM` is a reference — the builder confirms it
//! resolves to a kernel artifact via L0 introspection), and extracts the
//! directives [`build_vm`](super::build_vm) consumes (the `flavor` LABEL and
//! ENTRYPOINT). [`check_unwired_directives`] rejects directives not yet wired
//! into the bootable target.

use umf_core::ast::{AddSource, Ast, Directive, EntrypointInit, FromSource, Stage};
use umf_core::label;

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

/// Pull the boot-packaging flavor from a `LABEL org.imagilux.umf.flavor`
/// directive on the stage.
///
/// Returns the flavor value plus whether it was defaulted (label absent), so
/// the caller can warn. Default: `systemd-boot` (classic) — the common case;
/// `umf compile` validates the value and fails on an unrecognised one.
pub(super) fn pick_flavor(stage: &Stage) -> (&str, bool) {
    for directive in &stage.directives {
        if let Directive::Label(l) = directive
            && l.key.value.as_str() == label::FLAVOR
        {
            return (l.value.value.as_str(), false);
        }
    }
    ("systemd-boot", true)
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
            // Handled elsewhere or harmless metadata / runtime config.
            Directive::Label(_)
            | Directive::Env(_)
            | Directive::Arg(_)
            | Directive::Entrypoint(_)
            | Directive::Expose(_)
            | Directive::Enable(_)
            | Directive::Disable(_)
            | Directive::Hostname(_)
            | Directive::Locale(_)
            | Directive::Timezone(_)
            | Directive::Run(_) => {}

            // `ADD <oci-ref> <dst>` (an OCI image) supplies the base userland
            // (the rootfs) and is wired. Every other ADD form (local path, URL,
            // `--from=<stage>`) is not, in this single-stage release.
            Directive::Add(add) => {
                if !matches!(add.source, AddSource::Oci(_)) {
                    return Err(DiskBuildError::DirectiveNotWired {
                        directive: "ADD",
                        hint: "only `ADD <oci-ref> <dst>` (an OCI image userland) is wired into the bootable target; local / URL / `--from=<stage>` ADD lands in a follow-up",
                    });
                }
            }

            Directive::Shell(_) | Directive::User(_) | Directive::Workdir(_) => {
                return Err(DiskBuildError::DirectiveNotWired {
                    directive: directive_name(directive),
                    hint: "SHELL / USER / WORKDIR are not yet wired into the bootable target",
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
