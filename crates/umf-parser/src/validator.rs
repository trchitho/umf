//! Semantic validation pass over an [`Ast`].
//!
//! Catches the structural mistakes a syntactically-clean AST can still
//! contain — duplicate single-instance directives, stage-name collisions,
//! FIRMWARE without a kernel source on `FROM`, BOOTLOADER without FIRMWARE,
//! unikernel constraints from the compatibility matrix.
//!
//! What's **deliberately not** done here:
//!
//! - L0 introspection (reading `org.imagilux.umf.type` from the resolved
//!   `FROM` artifact). That's a registry/IO operation handled by the builder
//!   (issue #8) — the validator here can only see source. So "FIRMWARE +
//!   FROM <container-image>" passes the validator but the builder will reject
//!   it when it introspects the label and finds type ≠ kernel.
//! - `ADD --from=<stage>` reference checking. The grammar currently drops the
//!   `--from` on the floor (see `grammar.rs` "Known limitations"), so there's
//!   nothing to check yet.
//!
//! The checks here are pure functions over the AST and require no IO.

use std::collections::HashMap;

use umf_core::ast::{Ast, BootloaderKind, Directive, FromSource, RootfsSource, Span, Stage};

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
    check_firmware_implies_kernel_from(stage, diagnostics);
    check_bootloader_requires_firmware(stage, diagnostics);
    check_unikernel_constraints(stage, diagnostics);
}

/// Reject more than one of any directive that's structurally singular.
///
/// Per `docs/specification.md`, the following accept at most one instance per
/// stage: FIRMWARE, BOOTLOADER, ROOTFS, ENTRYPOINT, HOSTNAME, LOCALE, TIMEZONE.
/// Multi-instance directives (LABEL, ENV, ARG, RUN, ADD, EXPOSE, ENABLE,
/// DISABLE, SHELL, USER, WORKDIR) are not checked here.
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

/// `FIRMWARE` marks a bootable build (VM or bare metal) — `FROM` must resolve
/// to a kernel artifact, so `FROM scratch` is rejected. The kernel-artifact
/// label check itself runs in the builder (L0 introspection over the resolved
/// manifest); we just catch the structurally-obvious cases here.
fn check_firmware_implies_kernel_from(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    let firmware_span = stage.directives.iter().find_map(|d| match d {
        Directive::Firmware(f) => Some(f.span),
        _ => None,
    });
    let Some(firmware_span) = firmware_span else {
        return;
    };

    if matches!(stage.from.source, FromSource::Scratch) {
        diagnostics.push(
            Diagnostic::error(
                "bootable build requires FROM to resolve to a kernel artifact",
                Annotation::new(
                    stage.from.span,
                    "`FROM scratch` is rejected when FIRMWARE is set",
                ),
            )
            .with_note(Annotation::new(
                firmware_span,
                "FIRMWARE here selects a bootable target (VM / bare metal)",
            ))
            .with_hint(
                "set FROM to a published kernel artifact (e.g. `FROM imagilux/kernel-linux:7.0`) or remove FIRMWARE",
            ),
        );
    }
}

/// `BOOTLOADER` is VM-only: it installs into the L0 boot partition that
/// `FIRMWARE` creates. Without `FIRMWARE`, there is no boot partition to
/// install into, so a non-`none` `BOOTLOADER` value is rejected.
fn check_bootloader_requires_firmware(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    let firmware_present = stage
        .directives
        .iter()
        .any(|d| matches!(d, Directive::Firmware(_)));
    if firmware_present {
        return;
    }
    for directive in &stage.directives {
        if let Directive::Bootloader(b) = directive
            && !matches!(b.kind, BootloaderKind::None)
        {
            diagnostics.push(
                Diagnostic::error(
                    "BOOTLOADER requires FIRMWARE",
                    Annotation::new(
                        b.span,
                        "BOOTLOADER installs into the L0 boot partition created by FIRMWARE",
                    ),
                )
                .with_hint(
                    "add `FIRMWARE uefi` to enable the boot chain, or drop the BOOTLOADER directive",
                ),
            );
        }
    }
}

/// Unikernel target = `FIRMWARE` present + binary-form `ENTRYPOINT` (path or
/// exec). The unikernel has no userland, so `ROOTFS` must be `none` (or
/// absent).
fn check_unikernel_constraints(stage: &Stage, diagnostics: &mut Vec<Diagnostic>) {
    let firmware_present = stage
        .directives
        .iter()
        .any(|d| matches!(d, Directive::Firmware(_)));
    if !firmware_present {
        return;
    }
    let entry_span = stage.directives.iter().find_map(|d| match d {
        Directive::Entrypoint(e) if e.init.is_binary() => Some(e.span),
        _ => None,
    });
    let Some(entry_span) = entry_span else {
        return;
    };

    for directive in &stage.directives {
        if let Directive::Rootfs(r) = directive
            && !matches!(r.source, RootfsSource::None)
        {
            diagnostics.push(
                Diagnostic::error(
                    "ROOTFS is not valid for the unikernel target",
                    Annotation::new(r.span, "the unikernel target has no userland"),
                )
                .with_note(Annotation::new(
                    entry_span,
                    "binary-form ENTRYPOINT with FIRMWARE selects the unikernel target",
                ))
                .with_hint("set `ROOTFS none` or remove the ROOTFS directive"),
            );
        }
    }
}

// ----- internal classification helpers -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SingletonKind {
    Firmware,
    Bootloader,
    Rootfs,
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
        Directive::Entrypoint(_) => SingletonKind::Entrypoint,
        Directive::Hostname(_) => SingletonKind::Hostname,
        Directive::Locale(_) => SingletonKind::Locale,
        Directive::Timezone(_) => SingletonKind::Timezone,
        _ => return None,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn errors(source: &str) -> Vec<Diagnostic> {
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
FROM imagilux/kernel-linux:7.0
FIRMWARE uefi
BOOTLOADER systemd-boot
ROOTFS debian:bookworm
ENTRYPOINT systemd
");
    }

    #[test]
    fn minimal_unikernel_validates_clean() {
        ok("\
FROM imagilux/kernel-linux:7.0
FIRMWARE uefi
BOOTLOADER none
ROOTFS none
ENTRYPOINT /myapp
ADD myapp /myapp
");
    }

    #[test]
    fn duplicate_firmware_errors() {
        err_contains(
            "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nFIRMWARE uefi-secure\n",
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
    fn firmware_on_scratch_errors() {
        err_contains(
            "FROM scratch\nFIRMWARE uefi\n",
            "bootable build requires FROM to resolve to a kernel artifact",
        );
    }

    #[test]
    fn bootloader_without_firmware_errors() {
        err_contains(
            "FROM debian:bookworm\nBOOTLOADER grub\n",
            "BOOTLOADER requires FIRMWARE",
        );
    }

    #[test]
    fn bootloader_none_without_firmware_is_allowed() {
        ok("FROM debian:bookworm\nBOOTLOADER none\nENTRYPOINT none\n");
    }

    #[test]
    fn rootfs_on_non_scratch_is_allowed() {
        ok("FROM debian:bookworm\nROOTFS debian:bookworm\n");
    }

    #[test]
    fn unikernel_with_rootfs_errors() {
        err_contains(
            "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nROOTFS debian:bookworm\nENTRYPOINT /myapp\n",
            "ROOTFS is not valid for the unikernel target",
        );
    }

    #[test]
    fn unikernel_exec_form_with_rootfs_errors() {
        err_contains(
            "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nROOTFS debian:bookworm\nENTRYPOINT [\"/myapp\", \"--flag\"]\n",
            "ROOTFS is not valid for the unikernel target",
        );
    }

    #[test]
    fn entrypoint_path_in_container_is_allowed() {
        ok("FROM alpine:3.21\nENTRYPOINT /usr/sbin/nginx\n");
    }

    #[test]
    fn entrypoint_exec_form_in_container_is_allowed() {
        ok("FROM alpine:3.21\nENTRYPOINT [\"/usr/sbin/nginx\", \"-g\", \"daemon off;\"]\n");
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
