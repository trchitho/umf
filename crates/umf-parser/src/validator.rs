//! Semantic validation pass over an [`Ast`].
//!
//! Catches the structural mistakes a syntactically-clean AST can still
//! contain — duplicate single-instance directives and stage-name collisions.
//!
//! What's **deliberately not** done here:
//!
//! - L0 introspection (reading `org.imagilux.umf.type` from the resolved
//!   `FROM` artifact). That's a registry/IO operation handled by the builder
//!   (issue #8) — the validator here can only see source. So a bootable build
//!   whose `FROM` resolves to a non-kernel image passes the validator, but the
//!   builder rejects it when it introspects the label and finds type ≠ kernel.
//! - `ADD --from=<stage>` reference checking. The grammar currently drops the
//!   `--from` on the floor (see `grammar.rs` "Known limitations"), so there's
//!   nothing to check yet.
//!
//! The checks here are pure functions over the AST and require no IO.

use std::collections::HashMap;

use umf_core::ast::{Ast, Directive, Span, Stage};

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
}

/// Reject more than one of any directive that's structurally singular.
///
/// Per `docs/specification.md`, the following accept at most one instance per
/// stage: BOOTLOADER, ROOTFS, ENTRYPOINT, HOSTNAME, LOCALE, TIMEZONE.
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

// Bootable / kernel / bootloader coherence (e.g. `FROM scratch` can't be
// bootable, BOOTLOADER only applies to a kernel FROM) is checked at build time
// by the builder's L0 introspection, which can read the resolved `FROM`
// artifact's `type` label — the parser sees only source text and can't.

// ----- internal classification helpers -----

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SingletonKind {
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
    fn full_bootable_validates_clean() {
        ok("\
FROM imagilux/kernel-linux:7.0
BOOTLOADER systemd-boot
ROOTFS debian:bookworm
ENTRYPOINT systemd
");
    }

    #[test]
    fn minimal_appliance_validates_clean() {
        ok("\
FROM imagilux/kernel-linux:7.0
BOOTLOADER none
ROOTFS none
ENTRYPOINT /myapp
ADD myapp /myapp
");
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
    fn rootfs_on_non_scratch_is_allowed() {
        ok("FROM debian:bookworm\nROOTFS debian:bookworm\n");
    }

    #[test]
    fn appliance_with_rootfs_validates_clean() {
        // An appliance (binary ENTRYPOINT) runs as PID 1 on top of a rootfs;
        // ROOTFS is Optional for every bootable build, not forbidden (#160).
        ok("FROM imagilux/kernel-linux:7.0\nROOTFS debian:bookworm\nENTRYPOINT /myapp\n");
    }

    #[test]
    fn appliance_exec_form_with_rootfs_validates_clean() {
        ok(
            "FROM imagilux/kernel-linux:7.0\nROOTFS debian:bookworm\nENTRYPOINT [\"/myapp\", \"--flag\"]\n",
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
