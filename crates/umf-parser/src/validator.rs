//! Semantic validation pass over an [`Ast`].
//!
//! Catches the structural mistakes a syntactically-clean AST can still
//! contain — duplicate single-instance directives, name collisions across
//! stages, boot-chain directives on the wrong shape of `FROM`, unikernel
//! constraints that the matrix in `docs/compatibility.md` makes mandatory.
//!
//! What's **deliberately not** done here:
//!
//! - L0 introspection (reading `org.imagilux.umf.type` from the resolved
//!   `FROM` artifact). That's a registry/IO operation handled by the builder
//!   (issue #8) — the validator here can only see the source.
//! - `ADD --from=<stage>` reference checking. The grammar currently drops the
//!   `--from` on the floor (see `grammar.rs` "Known limitations"), so there's
//!   nothing to check yet.
//! - KERNEL producer-vs-consumer mode disambiguation. That's structural and
//!   depends on L0 — not derivable from source alone.
//!
//! The checks here are pure functions over the AST and require no IO.

use std::collections::HashMap;

use umf_core::ast::{
    Ast, Directive, EntrypointInit, FromSource, InitrdGenerator, RootfsSource, Span, Stage,
};

use crate::diagnostics::{Annotation, Diagnostic};

/// Run the semantic validation pass over `ast`. Returns one [`Diagnostic`] per
/// distinct problem found. Empty vector ⇒ the AST is structurally sound.
#[must_use]
pub fn validate(ast: &Ast) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    check_stage_name_uniqueness(ast, &mut diagnostics);
    for stage in &ast.stages {
        validate_stage(stage, &mut diagnostics);
    }
    diagnostics
}

// ----- cross-stage checks -----

fn check_stage_name_uniqueness(ast: &Ast, diagnostics: &mut Vec<Diagnostic>) {
    let mut seen: HashMap<&str, Span> = HashMap::new();
    for stage in &ast.stages {
        let Some(name) = &stage.name else { continue };
        if let Some(&first_span) = seen.get(name.value.as_str()) {
            diagnostics.push(
                Diagnostic::error(
                    format!("duplicate stage name `{}`", name.value),
                    Annotation::new(name.span, "redeclared here"),
                )
                .with_note(Annotation::new(first_span, "first declared here"))
                .with_hint("stage names must be unique within a multi-stage build"),
            );
        } else {
            seen.insert(name.value.as_str(), name.span);
        }
    }
}

// ----- per-stage checks -----

fn validate_stage(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    check_no_duplicate_singletons(stage, diagnostics);
    check_boot_chain_against_from(stage, diagnostics);
    check_unikernel_constraints(stage, diagnostics);
}

/// Reject more than one of any directive that's structurally singular.
///
/// Per `docs/specification.md`, the following accept at most one instance per
/// stage: FIRMWARE, BOOTLOADER, ROOTFS, KERNEL, INITRD, ENTRYPOINT, HOSTNAME,
/// LOCALE, TIMEZONE. Multi-instance directives (LABEL, ENV, ARG, RUN, ADD,
/// EXPOSE, ENABLE, DISABLE, SHELL, USER, WORKDIR) are not checked here.
fn check_no_duplicate_singletons(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    let mut firsts: HashMap<SingletonKind, Span> = HashMap::new();
    for directive in &stage.directives {
        let Some(kind) = singleton_kind(directive) else {
            continue;
        };
        let span = directive.span();
        if let Some(&first_span) = firsts.get(&kind) {
            diagnostics.push(
                Diagnostic::error(
                    format!("duplicate {} directive in stage", kind.label()),
                    Annotation::new(span, "duplicate here"),
                )
                .with_note(Annotation::new(first_span, "first declared here"))
                .with_hint(format!(
                    "{} accepts at most one instance per stage",
                    kind.label()
                )),
            );
        } else {
            firsts.insert(kind, span);
        }
    }
}

/// Boot-chain directives (FIRMWARE, BOOTLOADER, INITRD) require `FROM scratch`.
///
/// KERNEL is intentionally excluded — it has a *producer* mode that's valid on
/// a container-shaped `FROM`, and we can't distinguish producer vs consumer
/// from source alone (it's an L0-introspection decision; see issue #8).
/// ROOTFS is also excluded — it's allowed on a container-shaped `FROM` to set
/// the base userland.
fn check_boot_chain_against_from(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    if matches!(stage.from.source, FromSource::Scratch) {
        return;
    }
    for directive in &stage.directives {
        let directive_name = boot_chain_only_name(directive);
        let Some(name) = directive_name else { continue };
        diagnostics.push(
            Diagnostic::error(
                format!("{name} requires `FROM scratch`"),
                Annotation::new(
                    directive.span(),
                    "not allowed when FROM is an image reference",
                ),
            )
            .with_note(Annotation::new(
                stage.from.span,
                "this FROM is an image reference, not `scratch`",
            ))
            .with_hint(format!(
                "either switch to `FROM scratch` (full boot chain) or drop the {name} directive"
            )),
        );
    }
}

/// `ENTRYPOINT binary` selects the unikernel target — verify the rest of the
/// stage is consistent with that choice (no INITRD, no ROOTFS).
fn check_unikernel_constraints(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    let Some(entry_span) = stage.directives.iter().find_map(|d| match d {
        Directive::Entrypoint(e) if e.init == EntrypointInit::Binary => Some(e.span),
        _ => None,
    }) else {
        return;
    };

    for directive in &stage.directives {
        match directive {
            Directive::Initrd(i) if i.generator != InitrdGenerator::None => {
                diagnostics.push(
                    Diagnostic::error(
                        "INITRD is not valid for the unikernel target",
                        Annotation::new(i.span, "the unikernel target has no initramfs"),
                    )
                    .with_note(Annotation::new(
                        entry_span,
                        "`ENTRYPOINT binary` selects the unikernel target",
                    ))
                    .with_hint("set `INITRD none` or remove the INITRD directive"),
                );
            }
            Directive::Rootfs(r) if !matches!(r.source, RootfsSource::None) => {
                diagnostics.push(
                    Diagnostic::error(
                        "ROOTFS is not valid for the unikernel target",
                        Annotation::new(r.span, "the unikernel target has no userland"),
                    )
                    .with_note(Annotation::new(
                        entry_span,
                        "`ENTRYPOINT binary` selects the unikernel target",
                    ))
                    .with_hint("set `ROOTFS none` or remove the ROOTFS directive"),
                );
            }
            _ => {}
        }
    }
}

// ----- internal classification helpers -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SingletonKind {
    Firmware,
    Bootloader,
    Rootfs,
    Kernel,
    Initrd,
    Entrypoint,
    Hostname,
    Locale,
    Timezone,
}

impl SingletonKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Firmware => "FIRMWARE",
            Self::Bootloader => "BOOTLOADER",
            Self::Rootfs => "ROOTFS",
            Self::Kernel => "KERNEL",
            Self::Initrd => "INITRD",
            Self::Entrypoint => "ENTRYPOINT",
            Self::Hostname => "HOSTNAME",
            Self::Locale => "LOCALE",
            Self::Timezone => "TIMEZONE",
        }
    }
}

const fn singleton_kind(d: &Directive) -> Option<SingletonKind> {
    Some(match d {
        Directive::Firmware(_) => SingletonKind::Firmware,
        Directive::Bootloader(_) => SingletonKind::Bootloader,
        Directive::Rootfs(_) => SingletonKind::Rootfs,
        Directive::Kernel(_) => SingletonKind::Kernel,
        Directive::Initrd(_) => SingletonKind::Initrd,
        Directive::Entrypoint(_) => SingletonKind::Entrypoint,
        Directive::Hostname(_) => SingletonKind::Hostname,
        Directive::Locale(_) => SingletonKind::Locale,
        Directive::Timezone(_) => SingletonKind::Timezone,
        _ => return None,
    })
}

/// Names of directives that are boot-chain-only (require `FROM scratch`).
/// Returns `None` for directives that are legal on either FROM shape.
const fn boot_chain_only_name(d: &Directive) -> Option<&'static str> {
    match d {
        Directive::Firmware(_) => Some("FIRMWARE"),
        Directive::Bootloader(_) => Some("BOOTLOADER"),
        Directive::Initrd(_) => Some("INITRD"),
        // KERNEL: ambiguous (producer vs consumer mode) — not checked here.
        // ROOTFS: allowed on container-shaped FROM (sets base userland).
        _ => None,
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn errors(source: &str) -> Vec<Diagnostic> {
        // Use the full parse() so we exercise lex + grammar + validate.
        // parse() returns Err with all aggregated diagnostics if anything
        // fails; we want the validation-specific subset, so run the parse
        // and then re-run validate against the parsed AST.
        let ast = match crate::grammar::parse(source, crate::lexer::tokenize(source).0) {
            Ok(ast) => ast,
            Err(diags) => {
                panic!("syntactic parse should succeed for validator tests; got: {diags:?}")
            }
        };
        validate(&ast)
    }

    fn ok(source: &str) {
        let diags = errors(source);
        assert!(
            diags.is_empty(),
            "expected no validation errors but got: {diags:?}"
        );
    }

    fn err_contains(source: &str, substring: &str) {
        let diags = errors(source);
        assert!(
            diags.iter().any(|d| d.message.contains(substring)),
            "expected error containing `{substring}`, got: {diags:?}"
        );
    }

    #[test]
    fn empty_scratch_stage_validates_clean() {
        ok("FROM scratch\n");
    }

    #[test]
    fn simple_container_validates_clean() {
        ok("FROM alpine:3.21\nROOTFS alpine:3.21\nENTRYPOINT none\nRUN apk add nginx\n");
    }

    #[test]
    fn full_vm_validates_clean() {
        ok("\
FROM scratch
FIRMWARE uefi
BOOTLOADER systemd-boot
ROOTFS debian:bookworm
KERNEL linux:v7.0
INITRD auto
ENTRYPOINT systemd
");
    }

    #[test]
    fn duplicate_firmware_errors() {
        err_contains(
            "FROM scratch\nFIRMWARE uefi\nFIRMWARE uefi-secure\n",
            "duplicate FIRMWARE",
        );
    }

    #[test]
    fn duplicate_entrypoint_errors() {
        err_contains(
            "FROM scratch\nENTRYPOINT systemd\nENTRYPOINT openrc\n",
            "duplicate ENTRYPOINT",
        );
    }

    #[test]
    fn multiple_labels_allowed() {
        ok("FROM scratch\nLABEL a=1\nLABEL b=2\nLABEL c=3\n");
    }

    #[test]
    fn multiple_runs_allowed() {
        ok("FROM alpine:3.21\nRUN echo a\nRUN echo b\nRUN echo c\n");
    }

    #[test]
    fn firmware_on_non_scratch_errors() {
        err_contains(
            "FROM debian:bookworm\nFIRMWARE uefi\n",
            "FIRMWARE requires `FROM scratch`",
        );
    }

    #[test]
    fn bootloader_on_non_scratch_errors() {
        err_contains(
            "FROM debian:bookworm\nBOOTLOADER grub\n",
            "BOOTLOADER requires `FROM scratch`",
        );
    }

    #[test]
    fn initrd_on_non_scratch_errors() {
        err_contains(
            "FROM debian:bookworm\nINITRD auto\n",
            "INITRD requires `FROM scratch`",
        );
    }

    #[test]
    fn kernel_on_non_scratch_is_allowed() {
        // KERNEL has producer mode on container-shaped FROM — see L0 introspection rule.
        ok("FROM imagilux/kernel-build-env:v1\nKERNEL linux:v7.0\nADD ./config /.config\n");
    }

    #[test]
    fn rootfs_on_non_scratch_is_allowed() {
        // ROOTFS sets base userland; allowed on container-shaped FROM.
        ok("FROM debian:bookworm\nROOTFS debian:bookworm\n");
    }

    #[test]
    fn unikernel_with_initrd_errors() {
        err_contains(
            "FROM scratch\nFIRMWARE uefi\nKERNEL linux:v7.0\nINITRD auto\nENTRYPOINT binary\n",
            "INITRD is not valid for the unikernel target",
        );
    }

    #[test]
    fn unikernel_with_rootfs_errors() {
        err_contains(
            "FROM scratch\nFIRMWARE uefi\nKERNEL linux:v7.0\nROOTFS debian:bookworm\nENTRYPOINT binary\n",
            "ROOTFS is not valid for the unikernel target",
        );
    }

    #[test]
    fn unikernel_with_initrd_none_validates_clean() {
        ok("\
FROM scratch
FIRMWARE uefi
BOOTLOADER none
KERNEL linux:v7.0
INITRD none
ROOTFS none
ENTRYPOINT binary
ADD myapp /myapp
");
    }

    #[test]
    fn duplicate_stage_name_errors() {
        err_contains(
            "FROM debian:bookworm AS builder\nRUN make\n\nFROM alpine:3.21 AS builder\nRUN ls\n",
            "duplicate stage name",
        );
    }

    #[test]
    fn distinct_stage_names_validate_clean() {
        ok("\
FROM debian:bookworm AS builder
RUN make

FROM alpine:3.21 AS runtime
RUN ls
");
    }
}
