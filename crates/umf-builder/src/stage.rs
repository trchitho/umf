//! Multi-stage builder for the container target.
//!
//! Translates the UMF AST into a single BuildKit-flavoured Dockerfile, hands
//! it to a [`crate::runner::ContainerRunner`], and imports the final image
//! into our [`crate::registry::ImageLayout`]. BuildKit handles stage
//! scheduling, layer caching, and `COPY --from=<stage>` extraction; UMF's job
//! is the translation and the layout import.
//!
//! Why translate rather than orchestrate stage-by-stage in Rust? Three
//! reasons. First, BuildKit's stage scheduling and per-step caching is
//! battle-tested — re-implementing it would be substantial work for no
//! semantic gain on container builds. Second, `COPY --from=<stage>` is a
//! BuildKit primitive that handles cross-stage file extraction correctly
//! (symlinks, permissions, sparse files). Third, the Round 3 VM target will
//! need a different RUN backend anyway (micro-VM); the translation seam keeps
//! the container target's orchestration boundary clean.
//!
//! For container target only. Boot-chain directives (`FIRMWARE`,
//! `BOOTLOADER`, `KERNEL`, `INITRD`, `ROOTFS`) on the final stage are
//! rejected — they are Round 3 territory and require `FROM scratch`. The same
//! applies to `ENTRYPOINT` values other than `none`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use oci_client::manifest::{ImageIndexEntry, OciImageIndex, OciImageManifest};
use tempfile::TempDir;
use thiserror::Error;
use tokio::process::Command;
use tracing::debug;
use umf_core::ast::{
    Ast, Directive, ExposeProtocol, FromSource, Run, RunCommand, RunMountKind, ShellKind, Span,
    Stage,
};
use umf_core::l0::L0Kind;
use umf_core::label;

use crate::registry::ImageLayout;
use crate::registry::error::RegistryError;
use crate::registry::layout::sha256_digest;
use crate::runner::{ContainerRunner, RunnerError};

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by the multi-stage builder.
#[derive(Debug, Error)]
pub enum BuildError {
    /// A directive that's invalid for the container target was encountered.
    #[error("{directive} is not valid for the container target ({hint})")]
    UnsupportedDirective {
        /// Name of the directive that was rejected.
        directive: &'static str,
        /// Human-readable suggestion of what to do instead.
        hint: &'static str,
    },

    /// A directive whose UMF semantics the current docker-dispatch backend
    /// cannot faithfully honor was encountered.
    ///
    /// Temporary measure while the UMF-native engine is being built — once
    /// the new engine ships the gated semantics, this variant goes away.
    /// The `span` carries the directive's source position so the CLI can
    /// render an ariadne diagnostic if it wants.
    #[error(
        "{directive} cannot be lowered through the docker-dispatch backend ({reason}); \
        this is a temporary restriction while the UMF-native build engine is being implemented"
    )]
    DockerDispatchUnsupported {
        /// Name of the directive that was rejected.
        directive: &'static str,
        /// Source span of the offending directive.
        span: Span,
        /// Why the docker frontend cannot honor it.
        reason: &'static str,
    },

    /// `ADD --from=<name>` referenced a stage that doesn't exist in the AST.
    #[error("ADD --from={0:?}: no such stage in this build")]
    UnknownStage(String),

    /// A required field was malformed on the AST node.
    #[error("invalid {field}: {reason}")]
    InvalidField {
        /// Name of the AST field at fault.
        field: &'static str,
        /// Underlying reason.
        reason: String,
    },

    /// Layout-side error (blob missing, digest mismatch, …).
    #[error("registry layout: {0}")]
    Registry(#[from] RegistryError),

    /// Runner-side error (spawn failure, non-zero exit, etc.).
    #[error("runner: {0}")]
    Runner(#[from] RunnerError),

    /// Filesystem error.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),

    /// JSON encode/decode of an OCI document.
    #[error("OCI document: {0}")]
    Json(#[from] serde_json::Error),
}

// ── AST → Dockerfile translation ────────────────────────────────────────────

/// Translate an [`Ast`] into a single BuildKit-flavoured Dockerfile string.
///
/// Pure function — no IO, no runtime calls. The result is the Dockerfile the
/// builder hands to `docker build`. Rejects directives that don't apply to
/// the container target (boot-chain directives, non-`none` `ENTRYPOINT`).
///
/// The emitter automatically mirrors a handful of `org.imagilux.umf.*`
/// labels to the corresponding `org.opencontainers.image.*` annotations
/// so the standard OCI image fields (title, description, vendor, …)
/// surface in registry UIs that read them. User-set OCI labels always win
/// — the mirror only fills in slots the user hasn't already populated.
/// See [`emit_auto_oci_annotations`].
pub fn dockerfile_from_ast(ast: &Ast) -> Result<String, BuildError> {
    dockerfile_from_ast_at(ast, build_epoch_seconds())
}

/// Like [`dockerfile_from_ast`] but with an explicit "now" timestamp for
/// the `org.opencontainers.image.created` annotation. Used by tests to
/// pin the timestamp; the public entry point reads it from
/// `SOURCE_DATE_EPOCH` (for reproducible builds) or wall-clock UTC.
fn dockerfile_from_ast_at(ast: &Ast, now: i64) -> Result<String, BuildError> {
    check_docker_dispatch_compatibility(ast)?;

    let mut stage_names: BTreeMap<String, ()> = BTreeMap::new();
    for stage in &ast.stages {
        if let Some(name) = &stage.name {
            stage_names.insert(name.value.as_str().to_string(), ());
        }
    }

    let mut out = String::new();
    out.push_str("# syntax=docker/dockerfile:1\n");
    for stage in &ast.stages {
        emit_stage(&mut out, stage, &stage_names, now)?;
        out.push('\n');
    }
    Ok(out)
}

/// Reject directives whose UMF semantics the docker-dispatch backend
/// cannot honor.
///
/// `EXPOSE` should emit default-deny nftables rules; on the docker path it
/// degrades to plain image-config metadata and the firewalling is lost.
/// `ENABLE`/`DISABLE`/`HOSTNAME`/`LOCALE`/`TIMEZONE` should write the
/// in-image effect (service symlinks, /etc/hostname, /etc/locale.conf,
/// /etc/localtime) but the docker translation only persists them as
/// labels — the metadata survives the build, the actual configuration
/// does not.
///
/// Rather than silently producing an image that doesn't match the recipe,
/// reject up front. This gate is retired in #78 once the umf-engine path
/// implements the semantics natively.
fn check_docker_dispatch_compatibility(ast: &Ast) -> Result<(), BuildError> {
    for stage in &ast.stages {
        for directive in &stage.directives {
            if let Some((name, reason)) = docker_dispatch_unsupported(directive) {
                return Err(BuildError::DockerDispatchUnsupported {
                    directive: name,
                    span: directive.span(),
                    reason,
                });
            }
        }
    }
    Ok(())
}

/// Classify a directive against the docker-dispatch backend's limits.
///
/// `Some((name, reason))` ⇒ the directive's UMF semantics cannot be
/// faithfully lowered through `docker build`. `None` ⇒ the directive
/// either lowers cleanly or is already rejected elsewhere (e.g. the
/// boot-chain directives in [`emit_directive`]).
const fn docker_dispatch_unsupported(
    directive: &Directive,
) -> Option<(&'static str, &'static str)> {
    match directive {
        Directive::Expose(_) => Some((
            "EXPOSE",
            "UMF requires default-deny nftables emission; docker only honors EXPOSE as image-config metadata",
        )),
        Directive::Enable(_) => Some((
            "ENABLE",
            "the docker frontend has no concept of init-system unit linking",
        )),
        Directive::Disable(_) => Some((
            "DISABLE",
            "the docker frontend has no concept of init-system unit linking",
        )),
        Directive::Hostname(_) => Some((
            "HOSTNAME",
            "docker does not write /etc/hostname during build; the value would only survive as a label",
        )),
        Directive::Locale(_) => Some((
            "LOCALE",
            "docker does not write /etc/locale.conf during build; the value would only survive as a label",
        )),
        Directive::Timezone(_) => Some((
            "TIMEZONE",
            "docker does not write /etc/localtime during build; the value would only survive as a label",
        )),
        _ => None,
    }
}

/// Read the build timestamp in seconds since the UNIX epoch.
///
/// Honours `SOURCE_DATE_EPOCH` (Reproducible Builds convention); falls back
/// to wall-clock UTC; returns 0 if both fail (which is harmless — emits
/// `1970-01-01T00:00:00Z` rather than panicking).
fn build_epoch_seconds() -> i64 {
    if let Ok(s) = std::env::var("SOURCE_DATE_EPOCH")
        && let Ok(n) = s.parse::<i64>()
    {
        return n;
    }
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn emit_stage(
    out: &mut String,
    stage: &Stage,
    known_stages: &BTreeMap<String, ()>,
    now: i64,
) -> Result<(), BuildError> {
    // FROM line
    out.push_str("FROM ");
    match &stage.from.source {
        FromSource::Scratch => {
            return Err(BuildError::UnsupportedDirective {
                directive: "FROM scratch",
                hint: "container target requires a non-scratch L0 — use FROM <image>:<tag>",
            });
        }
        FromSource::Reference(spanned) => out.push_str(spanned.value.as_str()),
    }
    if let Some(name) = &stage.name {
        out.push_str(" AS ");
        out.push_str(name.value.as_str());
    }
    out.push('\n');

    // Directives
    for directive in &stage.directives {
        emit_directive(out, directive, known_stages)?;
    }

    // Auto-emitted standard OCI annotations (mirror from UMF labels + the
    // build timestamp), appended after the user's directives so they're easy
    // to find at the bottom of each stage's output.
    emit_auto_oci_annotations(out, stage, now);

    Ok(())
}

/// OCI image-spec annotation → UMF label suffix(es) that populate it.
///
/// First matching source wins (so an explicit `org.imagilux.umf.authors`
/// takes precedence over `org.imagilux.umf.author` when both are set).
/// User-set `org.opencontainers.image.<key>` always takes precedence over
/// any mirror — the mirror only fills slots the user hasn't populated.
const OCI_LABEL_MIRRORS: &[(&str, &[&str])] = &[
    ("authors", &["authors", "author"]),
    ("title", &["title", "name"]),
    ("description", &["description"]),
    ("vendor", &["vendor"]),
    ("licenses", &["licenses", "license"]),
    ("url", &["url"]),
    ("source", &["source"]),
    ("documentation", &["documentation"]),
    ("version", &["version"]),
    ("revision", &["revision"]),
    ("created", &["created"]),
];

/// OCI annotation namespace prefix.
const OCI_PREFIX: &str = "org.opencontainers.image.";
/// UMF label namespace prefix.
const UMF_PREFIX: &str = "org.imagilux.umf.";

/// `true` when `umf_suffix` (the part after `org.imagilux.umf.`) is the
/// source of an [`OCI_LABEL_MIRRORS`] entry — i.e. an OCI standard label
/// carries the same information.
///
/// Used by [`emit_directive`] to drop `LABEL org.imagilux.umf.<suffix>=…`
/// lines from the Dockerfile when the corresponding `org.opencontainers.image.*`
/// label will be emitted by [`emit_auto_oci_annotations`] — same data, one
/// namespace, one history entry instead of two.
fn umf_label_is_mirrored_to_oci(umf_suffix: &str) -> bool {
    OCI_LABEL_MIRRORS
        .iter()
        .any(|(_, sources)| sources.contains(&umf_suffix))
}

/// Write the auto-emitted standard OCI annotations, one `LABEL` line per
/// slot.
///
/// Inspects `stage`'s `Directive::Label` directives, builds two maps —
/// explicit OCI labels already set and `org.imagilux.umf.*` candidate
/// sources — then for each entry in [`OCI_LABEL_MIRRORS`] emits a
/// `LABEL org.opencontainers.image.<key>=<value>` line when (a) the OCI
/// key isn't already set explicitly and (b) some UMF source has a value.
/// Always emits `org.opencontainers.image.created` with the build
/// timestamp from `now` unless either an OCI- or UMF-namespaced `created`
/// label was provided explicitly.
///
/// One LABEL line per slot is deliberate: registry UIs list each one as
/// its own history entry so the operator can see each annotation's value
/// in isolation. Bundling them onto a single line collapses the listing
/// and was reverted in <https://github.com/imagilux/umf/pull/72>.
fn emit_auto_oci_annotations(out: &mut String, stage: &Stage, now: i64) {
    let mut existing_oci: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
    let mut umf_sources: std::collections::BTreeMap<&str, &str> = std::collections::BTreeMap::new();
    for d in &stage.directives {
        if let Directive::Label(l) = d {
            let key = l.key.value.as_str();
            if let Some(oci_key) = key.strip_prefix(OCI_PREFIX) {
                existing_oci.insert(oci_key);
            } else if let Some(umf_suffix) = key.strip_prefix(UMF_PREFIX) {
                umf_sources.insert(umf_suffix, l.value.value.as_str());
            }
        }
    }

    let mut emit = |key: &str, value: &str| {
        out.push_str(&format!(
            "LABEL {OCI_PREFIX}{key}={}\n",
            quote_dockerfile(value),
        ));
    };

    for (oci_key, sources) in OCI_LABEL_MIRRORS {
        if existing_oci.contains(oci_key) {
            continue;
        }
        for src in *sources {
            if let Some(value) = umf_sources.get(src) {
                emit(oci_key, value);
                break;
            }
        }
    }

    // `created` falls back to the build timestamp when no source supplied
    // a value (either via OCI or via the UMF mirror).
    let has_explicit_created =
        existing_oci.contains("created") || umf_sources.contains_key("created");
    if !has_explicit_created {
        emit("created", &format_iso8601_utc(now));
    }
}

/// Format a UNIX epoch second count as an ISO 8601 / RFC 3339 timestamp in
/// UTC, e.g. `2026-05-22T16:28:26Z`. Matches the format the OCI image-spec
/// requires for `org.opencontainers.image.created`.
fn format_iso8601_utc(secs: i64) -> String {
    let (y, mo, d, h, mi, s) = civil_from_epoch(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// Decompose a UNIX epoch second count into `(year, month, day, hour, minute,
/// second)` in UTC, without leap-second handling.
///
/// Uses Howard Hinnant's public-domain `civil_from_days` algorithm
/// (<https://howardhinnant.github.io/date_algorithms.html#civil_from_days>),
/// inlined here so `umf-core` and `umf-builder` stay free of a `chrono` /
/// `time` dependency just to format a single annotation.
fn civil_from_epoch(secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_in_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_in_day / 3600;
    let minute = (secs_in_day % 3600) / 60;
    let second = secs_in_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    #[allow(clippy::cast_possible_truncation)]
    let y = (y + i64::from(m <= 2)) as i32;
    (y, m, d, hour, minute, second)
}

fn emit_directive(
    out: &mut String,
    directive: &Directive,
    known_stages: &BTreeMap<String, ()>,
) -> Result<(), BuildError> {
    match directive {
        Directive::Label(label) => {
            // Drop `LABEL org.imagilux.umf.<suffix>=…` when there's a
            // matching `org.opencontainers.image.*` mirror —
            // `emit_auto_oci_annotations` will emit the standard OCI
            // version with the same value, avoiding duplicate metadata
            // and the redundant `(empty)` history entry that would
            // produce.
            if let Some(suffix) = label.key.value.as_str().strip_prefix(UMF_PREFIX)
                && umf_label_is_mirrored_to_oci(suffix)
            {
                return Ok(());
            }
            out.push_str(&format!(
                "LABEL {}={}\n",
                label.key.value,
                quote_dockerfile(label.value.value.as_str()),
            ));
        }
        Directive::Env(env) => {
            out.push_str(&format!(
                "ENV {}={}\n",
                env.key.value,
                quote_dockerfile(env.value.value.as_str()),
            ));
        }
        Directive::Arg(arg) => {
            out.push_str("ARG ");
            out.push_str(arg.name.value.as_str());
            if let Some(default) = &arg.default {
                out.push('=');
                out.push_str(&quote_dockerfile(default.value.as_str()));
            }
            out.push('\n');
        }
        Directive::Shell(shell) => {
            // SHELL takes an exec-form array.
            let argv = shell_kind_to_argv(&shell.kind);
            out.push_str(&format!(
                "SHELL {}\n",
                serde_json::to_string(&argv).map_err(BuildError::Json)?
            ));
        }
        Directive::User(user) => {
            out.push_str(&format!("USER {}\n", user.name.value));
        }
        Directive::Workdir(wd) => {
            out.push_str(&format!("WORKDIR {}\n", wd.path.value));
        }
        Directive::Run(run) => emit_run(out, run)?,
        Directive::Add(add) => {
            // UMF `ADD --from=<stage>` translates to Docker `COPY --from=<stage>`
            // (the only Docker directive that supports cross-stage copy).
            if let Some(from) = &add.from {
                if !known_stages.contains_key(from.value.as_str()) {
                    return Err(BuildError::UnknownStage(from.value.as_str().to_string()));
                }
                out.push_str(&format!(
                    "COPY --from={} {} {}\n",
                    from.value,
                    add.source.as_str(),
                    add.destination.value
                ));
            } else {
                out.push_str(&format!(
                    "ADD {} {}\n",
                    add.source.as_str(),
                    add.destination.value
                ));
            }
        }
        Directive::Entrypoint(ep) => {
            use umf_core::ast::EntrypointInit;
            match &ep.init {
                EntrypointInit::None => { /* container runtime supplies PID 1 */ }
                EntrypointInit::Path(s) => {
                    // Shell form ENTRYPOINT /path [args...] — Dockerfile shell form.
                    out.push_str(&format!("ENTRYPOINT {}\n", s.value));
                }
                EntrypointInit::Exec(argv) => {
                    let joined = argv
                        .iter()
                        .map(|a| format!("\"{}\"", a.value.replace('"', "\\\"")))
                        .collect::<Vec<_>>()
                        .join(", ");
                    out.push_str(&format!("ENTRYPOINT [{joined}]\n"));
                }
                EntrypointInit::Systemd | EntrypointInit::OpenRc => {
                    return Err(BuildError::UnsupportedDirective {
                        directive: "ENTRYPOINT systemd/openrc",
                        hint: "init systems only apply to VM/bootc targets — container target accepts a binary path, exec form, or `none`",
                    });
                }
            }
        }
        Directive::Expose(expose) => {
            let proto = match expose.protocol {
                ExposeProtocol::Tcp => "tcp",
                ExposeProtocol::Udp => "udp",
            };
            out.push_str(&format!("EXPOSE {}/{}\n", expose.port, proto));
        }
        // Runtime config that only applies to VM/bootc/unikernel — emit as a
        // label so the metadata survives the build, with no in-image effect.
        // The builder for those targets will read the labels and apply them.
        Directive::Enable(e) => {
            out.push_str(&format!(
                "LABEL org.imagilux.umf.enable.{}=\"true\"\n",
                e.service.value.as_str()
            ));
        }
        Directive::Disable(d) => {
            out.push_str(&format!(
                "LABEL org.imagilux.umf.disable.{}=\"true\"\n",
                d.service.value.as_str()
            ));
        }
        Directive::Hostname(h) => {
            out.push_str(&format!(
                "LABEL org.imagilux.umf.hostname={}\n",
                quote_dockerfile(h.hostname.value.as_str())
            ));
        }
        Directive::Locale(l) => {
            out.push_str(&format!(
                "LABEL org.imagilux.umf.locale={}\n",
                quote_dockerfile(l.locale.value.as_str())
            ));
        }
        Directive::Timezone(t) => {
            out.push_str(&format!(
                "LABEL org.imagilux.umf.timezone={}\n",
                quote_dockerfile(t.timezone.value.as_str())
            ));
        }
        // Boot-chain directives apply only to VM/bootc targets, not the
        // container-target translation handled here.
        Directive::Firmware(_) => {
            return Err(BuildError::UnsupportedDirective {
                directive: "FIRMWARE",
                hint: "FIRMWARE marks VM intent — not valid in the container target",
            });
        }
        Directive::Bootloader(_) => {
            return Err(BuildError::UnsupportedDirective {
                directive: "BOOTLOADER",
                hint: "BOOTLOADER is VM-only — not valid in the container target",
            });
        }
        Directive::Rootfs(_) => {
            return Err(BuildError::UnsupportedDirective {
                directive: "ROOTFS",
                hint: "container target consumes the rootfs via FROM, not the ROOTFS directive",
            });
        }
    }
    Ok(())
}

fn emit_run(out: &mut String, run: &Run) -> Result<(), BuildError> {
    out.push_str("RUN");
    for mount in &run.mounts {
        match &mount.kind {
            RunMountKind::Secret { id, target } => {
                out.push_str(" --mount=type=secret,id=");
                out.push_str(id.value.as_str());
                if let Some(t) = target {
                    out.push_str(",target=");
                    out.push_str(t.value.as_str());
                }
            }
        }
    }
    out.push(' ');
    match &run.command {
        RunCommand::Shell(s) => {
            out.push_str(&s.value);
            out.push('\n');
        }
        RunCommand::Exec(argv) => {
            let argv_strs: Vec<&str> = argv.iter().map(|s| s.value.as_str()).collect();
            out.push_str(&serde_json::to_string(&argv_strs).map_err(BuildError::Json)?);
            out.push('\n');
        }
    }
    Ok(())
}

fn shell_kind_to_argv(kind: &ShellKind) -> Vec<String> {
    match kind {
        ShellKind::Bash => vec!["/bin/bash".into(), "-c".into()],
        ShellKind::Sh => vec!["/bin/sh".into(), "-c".into()],
        ShellKind::Powershell => vec!["pwsh".into(), "-Command".into()],
        ShellKind::None => vec![],
    }
}

/// Dockerfile-style quoting — wraps in double quotes and escapes embedded
/// quotes and backslashes. Sufficient for LABEL / ENV / ARG values.
fn quote_dockerfile(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

// ── Builder options (secrets, --platform) ───────────────────────────────────

/// Optional inputs to a multi-stage build: BuildKit secrets to expose to
/// `RUN --mount=type=secret` steps, a target platform for cross-arch builds,
/// and whether to keep the runtime tag after the build.
#[derive(Debug, Default, Clone)]
pub struct BuilderOptions {
    /// Secrets to expose to the build. Each entry's `id` matches a
    /// `RUN --mount=type=secret,id=<id>` declaration in the AST.
    pub secrets: Vec<SecretInput>,
    /// Target platform in `<os>/<arch>` form (Buildx convention), e.g.
    /// `"linux/arm64"`. Passed through as `--platform=<value>` to the
    /// runtime. `None` builds for the host platform.
    pub platform: Option<String>,
    /// When `true`, the runtime image is tagged with `final_ref` directly and
    /// kept after the build so `docker run <final_ref>` works without an
    /// extra load step. When `false` (default), a temporary tag is used and
    /// removed after the layout import completes.
    pub keep_runtime_tag: bool,
}

/// One secret to expose during a build.
///
/// Each secret is bound to an `id` referenced in the AST via
/// `RUN --mount=type=secret,id=<id>`. The runtime never persists the secret
/// into a layer; it is only readable while the RUN runs.
#[derive(Debug, Clone)]
pub struct SecretInput {
    /// Secret identifier — must match the `id=` on a `RUN --mount=type=secret`.
    pub id: String,
    /// Where the secret comes from.
    pub source: SecretSource,
}

/// How a [`SecretInput`] is sourced.
#[derive(Debug, Clone)]
pub enum SecretSource {
    /// Read the secret from an existing file on the host.
    File(PathBuf),
    /// Use the provided bytes; the builder writes them to a temp file for
    /// the duration of the build, then deletes the file.
    Inline(Vec<u8>),
    /// Read the secret from a host environment variable by name. The variable
    /// must be set in the parent process or in the runner's environment.
    Env {
        /// Name of the environment variable to read.
        name: String,
    },
}

// ── Multi-stage build ───────────────────────────────────────────────────────

/// Build the AST as a multi-stage container image.
///
/// Translates the AST to a Dockerfile, hands it to `docker build` with
/// `context_dir` as the build context (plus any options from `options`),
/// then imports the final image into `layout` under `final_ref`.
///
/// `options` carries BuildKit secrets and an optional `--platform` value.
/// Pass `&BuilderOptions::default()` if neither is needed.
///
/// The runtime image's intermediate tag is removed after import so the
/// runtime image store doesn't fill with stale tags.
pub async fn build_multi_stage(
    runner: &ContainerRunner,
    layout: &ImageLayout,
    context_dir: &Path,
    ast: &Ast,
    final_ref: &str,
    options: &BuilderOptions,
) -> Result<ImageIndexEntry, BuildError> {
    let dockerfile_text = dockerfile_from_ast(ast)?;

    // Write the Dockerfile alongside the build context so docker can find it.
    let scratch = TempDir::new()?;
    let dockerfile_path = scratch.path().join("umf.Dockerfile");
    fs::write(&dockerfile_path, dockerfile_text.as_bytes())?;

    // Materialise inline secrets into the scratch tempdir so we can give
    // `docker build` an absolute path. The TempDir's destructor removes them
    // along with the Dockerfile once this function returns.
    let secret_args = materialise_secrets(&options.secrets, scratch.path())?;

    let runtime_tag = if options.keep_runtime_tag {
        final_ref.to_string()
    } else {
        format!("umf-build:{}", short_id())
    };
    runtime_build(
        runner,
        context_dir,
        &dockerfile_path,
        &runtime_tag,
        &secret_args,
        options.platform.as_deref(),
    )
    .await?;

    let entry = import_runtime_image_to_layout(runner, layout, &runtime_tag, final_ref).await?;

    if !options.keep_runtime_tag {
        let _ = runtime_rmi(runner, &runtime_tag).await;
    }

    Ok(entry)
}

/// Resolved CLI arguments for one secret, ready to pass to `docker build`.
struct ResolvedSecretArg {
    flag: String,
}

fn materialise_secrets(
    secrets: &[SecretInput],
    scratch: &Path,
) -> Result<Vec<ResolvedSecretArg>, BuildError> {
    let mut out = Vec::with_capacity(secrets.len());
    for (i, secret) in secrets.iter().enumerate() {
        let flag = match &secret.source {
            SecretSource::File(path) => format!("id={},src={}", secret.id, path.display(),),
            SecretSource::Inline(data) => {
                let path = scratch.join(format!("umf-secret-{i}"));
                fs::write(&path, data)?;
                format!("id={},src={}", secret.id, path.display())
            }
            SecretSource::Env { name } => format!("id={},env={}", secret.id, name),
        };
        out.push(ResolvedSecretArg { flag });
    }
    Ok(out)
}

async fn runtime_build(
    runner: &ContainerRunner,
    context_dir: &Path,
    dockerfile: &Path,
    tag: &str,
    secrets: &[ResolvedSecretArg],
    platform: Option<&str>,
) -> Result<(), BuildError> {
    let mut cmd = Command::new(runner.binary());
    cmd.arg("build").args(["-t", tag, "-f"]).arg(dockerfile);
    for secret in secrets {
        cmd.arg("--secret").arg(&secret.flag);
    }
    if let Some(p) = platform {
        cmd.arg(format!("--platform={p}"));
    }
    cmd.arg(context_dir);
    let output = run_to_completion(cmd).await?;
    if !output.status.success() {
        return Err(BuildError::Runner(RunnerError::NonZeroExit {
            summary: format!("{} build", runner.name()),
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }));
    }
    Ok(())
}

async fn runtime_rmi(runner: &ContainerRunner, tag: &str) -> Result<(), BuildError> {
    let mut cmd = Command::new(runner.binary());
    cmd.args(["rmi", "-f", tag]);
    let _ = run_to_completion(cmd).await?;
    Ok(())
}

async fn run_to_completion(mut cmd: Command) -> Result<std::process::Output, BuildError> {
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.output().await.map_err(BuildError::Io)
}

fn short_id() -> String {
    let mut hasher = sha2::Sha256::new();
    use sha2::Digest as _;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

// ── Runtime image → layout import ───────────────────────────────────────────

/// Save the runtime image at `runtime_tag`, parse the resulting OCI archive,
/// copy every blob into `layout`, and upsert `ref_name` to point at the
/// manifest.
///
/// Symmetric to [`crate::runner::load_image_from_layout`].
pub async fn import_runtime_image_to_layout(
    runner: &ContainerRunner,
    layout: &ImageLayout,
    runtime_tag: &str,
    ref_name: &str,
) -> Result<ImageIndexEntry, BuildError> {
    let scratch = TempDir::new()?;
    let archive_path = scratch.path().join("image.oci.tar");

    let mut cmd = Command::new(runner.binary());
    cmd.arg("save")
        .arg("-o")
        .arg(&archive_path)
        .arg(runtime_tag);
    let output = run_to_completion(cmd).await?;
    if !output.status.success() {
        return Err(BuildError::Runner(RunnerError::NonZeroExit {
            summary: format!("{} save", runner.name()),
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }));
    }

    import_oci_archive_into_layout(&archive_path, layout, ref_name)
}

fn import_oci_archive_into_layout(
    archive_path: &Path,
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<ImageIndexEntry, BuildError> {
    let bytes = fs::read(archive_path)?;
    let members = collect_tar_members(&bytes)?;

    // Distinguish OCI archive (oci-layout + index.json at root) from
    // docker-archive (manifest.json at root). For docker-archive, the layers
    // are uncompressed `layer.tar` files at non-content-addressed paths; for
    // OCI archive the blobs/sha256/<hex> layout matches our own.
    if members.contains_key("oci-layout") && members.contains_key("index.json") {
        import_oci_layout_archive(&members, layout, ref_name)
    } else if members.contains_key("manifest.json") {
        import_docker_archive(&members, layout, ref_name)
    } else {
        Err(BuildError::Registry(RegistryError::InvalidLayout(
            "archive has neither oci-layout nor manifest.json at root".into(),
        )))
    }
}

fn import_oci_layout_archive(
    members: &BTreeMap<String, Vec<u8>>,
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<ImageIndexEntry, BuildError> {
    // OCI archive layers are already gzipped — we recover layer bytes + diff_ids
    // from the manifest + config and route through emit_image so the resulting
    // layout entry carries the UMF labels (org.imagilux.umf.type / .spec).
    use crate::image::LayerSource;
    use bytes::Bytes;

    let index_bytes = members.get("index.json").ok_or_else(|| {
        BuildError::Registry(RegistryError::InvalidLayout("missing index.json".into()))
    })?;
    let index: OciImageIndex = serde_json::from_slice(index_bytes)?;
    let first = index.manifests.first().ok_or_else(|| {
        BuildError::Registry(RegistryError::InvalidLayout(
            "index.json has no manifests".into(),
        ))
    })?;
    let manifest_bytes = lookup_blob(members, &first.digest)?;
    let manifest: OciImageManifest = serde_json::from_slice(manifest_bytes)?;
    let config_bytes = lookup_blob(members, &manifest.config.digest)?;
    let config_value: serde_json::Value = serde_json::from_slice(config_bytes)?;

    let diff_ids = extract_diff_ids(&config_value);
    if diff_ids.len() != manifest.layers.len() {
        return Err(BuildError::Registry(RegistryError::InvalidLayout(format!(
            "OCI archive layer count {} != diff_ids count {}",
            manifest.layers.len(),
            diff_ids.len(),
        ))));
    }

    let mut layer_sources = Vec::with_capacity(manifest.layers.len());
    for (descriptor, diff_id) in manifest.layers.iter().zip(diff_ids.iter()) {
        let blob = lookup_blob(members, &descriptor.digest)?;
        layer_sources.push(LayerSource {
            data: Bytes::from(blob.clone()),
            media_type: descriptor.media_type.clone(),
            diff_id: diff_id.clone(),
        });
    }

    let image_config = config_from_docker_config_value(&config_value);
    crate::image::emit_image(layout, &layer_sources, &image_config, ref_name)
        .map_err(BuildError::from)
}

fn import_docker_archive(
    members: &BTreeMap<String, Vec<u8>>,
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<ImageIndexEntry, BuildError> {
    // docker-archive layout (legacy):
    //   manifest.json — [{ Config: "<sha>.json", Layers: ["<sha>/layer.tar", ...], RepoTags: [...] }]
    //   <sha>.json — the image config
    //   <sha>/layer.tar — the layer, uncompressed
    //
    // Translation: gzip each layer (recomputing the compressed digest),
    // synthesise an OCI image manifest pointing at the config + gzipped
    // layers, write everything to the layout.
    use crate::image::LayerSource;
    use bytes::Bytes;

    #[derive(serde::Deserialize)]
    struct DockerManifestEntry {
        #[serde(rename = "Config")]
        config: String,
        #[serde(rename = "Layers")]
        layers: Vec<String>,
    }

    let manifest_bytes = members.get("manifest.json").ok_or_else(|| {
        BuildError::Registry(RegistryError::InvalidLayout("missing manifest.json".into()))
    })?;
    let entries: Vec<DockerManifestEntry> = serde_json::from_slice(manifest_bytes)?;
    let entry = entries.first().ok_or_else(|| {
        BuildError::Registry(RegistryError::InvalidLayout(
            "manifest.json has no entries".into(),
        ))
    })?;

    let config_bytes = members.get(&entry.config).ok_or_else(|| {
        BuildError::Registry(RegistryError::InvalidLayout(format!(
            "config {} not in archive",
            entry.config
        )))
    })?;
    let config_value: serde_json::Value = serde_json::from_slice(config_bytes)?;
    let diff_ids = extract_diff_ids(&config_value);
    if diff_ids.len() != entry.layers.len() {
        return Err(BuildError::Registry(RegistryError::InvalidLayout(format!(
            "docker-archive layer count {} != diff_ids count {}",
            entry.layers.len(),
            diff_ids.len(),
        ))));
    }

    let mut layer_sources = Vec::with_capacity(entry.layers.len());
    for (path, diff_id) in entry.layers.iter().zip(diff_ids.iter()) {
        let uncompressed = members.get(path).ok_or_else(|| {
            BuildError::Registry(RegistryError::InvalidLayout(format!(
                "layer {path} not in archive"
            )))
        })?;
        let gz = gzip_bytes(uncompressed)?;
        layer_sources.push(LayerSource {
            data: Bytes::from(gz),
            media_type: oci_client::manifest::IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string(),
            diff_id: diff_id.clone(),
        });
    }

    let image_config = config_from_docker_config_value(&config_value);
    crate::image::emit_image(layout, &layer_sources, &image_config, ref_name)
        .map_err(BuildError::from)
}

fn extract_diff_ids(config_value: &serde_json::Value) -> Vec<String> {
    config_value
        .get("rootfs")
        .and_then(|r| r.get("diff_ids"))
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Translate a docker / OCI image config JSON document into our public
/// [`crate::image::ImageConfig`] so the resulting layout entry has the same
/// runtime-config metadata as the source image, plus UMF labels injected by
/// `emit_image`.
fn config_from_docker_config_value(config_value: &serde_json::Value) -> crate::image::ImageConfig {
    let architecture = config_value
        .get("architecture")
        .and_then(|v| v.as_str())
        .unwrap_or("amd64")
        .to_string();
    let os = config_value
        .get("os")
        .and_then(|v| v.as_str())
        .unwrap_or("linux")
        .to_string();

    let mut container = crate::image::ContainerConfig::default();
    if let Some(cfg) = config_value.get("config") {
        if let Some(env) = cfg.get("Env").and_then(|v| v.as_array()) {
            container.env = env
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
        }
        if let Some(entrypoint) = cfg.get("Entrypoint").and_then(|v| v.as_array()) {
            let argv: Vec<String> = entrypoint
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if !argv.is_empty() {
                container.entrypoint = Some(argv);
            }
        }
        if let Some(cmd) = cfg.get("Cmd").and_then(|v| v.as_array()) {
            let argv: Vec<String> = cmd
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            if !argv.is_empty() {
                container.cmd = Some(argv);
            }
        }
        if let Some(wd) = cfg.get("WorkingDir").and_then(|v| v.as_str())
            && !wd.is_empty()
        {
            container.working_dir = Some(wd.to_string());
        }
        if let Some(user) = cfg.get("User").and_then(|v| v.as_str())
            && !user.is_empty()
        {
            container.user = Some(user.to_string());
        }
        if let Some(labels) = cfg.get("Labels").and_then(|v| v.as_object()) {
            for (k, v) in labels {
                if let Some(s) = v.as_str() {
                    // emit_image re-injects the UMF type/spec labels, so skip them
                    // here to avoid leaving a stale value behind.
                    if k == label::TYPE || k == label::SPEC_VERSION {
                        continue;
                    }
                    container.labels.insert(k.clone(), s.to_string());
                }
            }
        }
    }

    // Carry the upstream image's per-step `history` through to the OCI
    // image config we'll write out. Registry UIs (zot, Harbor, Artifactory)
    // surface `history[i].created_by` as the layer's "Command" — preserving
    // it is what makes those UIs informative rather than blank.
    let history = config_value
        .get("history")
        .and_then(|v| v.as_array())
        .map(|entries| {
            entries
                .iter()
                .map(|entry| crate::image::HistoryEntry {
                    created: entry
                        .get("created")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    created_by: entry
                        .get("created_by")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    author: entry
                        .get("author")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    comment: entry
                        .get("comment")
                        .and_then(|v| v.as_str())
                        .map(str::to_string),
                    empty_layer: entry
                        .get("empty_layer")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default();

    crate::image::ImageConfig {
        architecture,
        os,
        created: None,
        author: None,
        container,
        history,
        umf_type: L0Kind::Container,
        umf_spec: None,
    }
}

fn lookup_blob<'a>(
    members: &'a BTreeMap<String, Vec<u8>>,
    digest: &str,
) -> Result<&'a Vec<u8>, BuildError> {
    let hex = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| BuildError::Registry(RegistryError::MalformedDigest(digest.to_string())))?;
    members.get(&format!("blobs/sha256/{hex}")).ok_or_else(|| {
        BuildError::Registry(RegistryError::InvalidLayout(format!(
            "blob {digest} missing from archive"
        )))
    })
}

fn collect_tar_members(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, BuildError> {
    let mut out = BTreeMap::new();
    let mut archive = tar::Archive::new(bytes);
    for entry in archive.entries()? {
        use std::io::Read as _;
        let mut entry = entry?;
        let path = entry
            .path()?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_string();
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf)?;
        out.insert(path, buf);
    }
    Ok(out)
}

fn gzip_bytes(input: &[u8]) -> Result<Vec<u8>, BuildError> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut encoder = GzEncoder::new(&mut out, Compression::default());
    encoder.write_all(input)?;
    encoder.finish()?;
    let _ = sha256_digest(&out); // sanity: produces a digest
    debug!("gzipped {} bytes -> {} bytes", input.len(), out.len());
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use umf_parser::parse;

    #[test]
    fn single_stage_translates_to_minimal_dockerfile() {
        let src = "FROM debian:bookworm\nRUN echo hi\nENV FOO=bar\n";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        assert!(dockerfile.contains("FROM debian:bookworm\n"));
        assert!(dockerfile.contains("RUN echo hi\n"));
        assert!(dockerfile.contains("ENV FOO=\"bar\"\n"));
    }

    #[test]
    fn multi_stage_emits_as_clauses_and_copy_from() {
        let src = "\
FROM debian:bookworm AS builder
RUN make
ADD ./src /work

FROM debian:bookworm-slim
ADD --from=builder /work/output /usr/local/bin/output
";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        assert!(dockerfile.contains("FROM debian:bookworm AS builder\n"));
        assert!(dockerfile.contains("FROM debian:bookworm-slim\n"));
        assert!(dockerfile.contains("COPY --from=builder /work/output /usr/local/bin/output\n"));
        assert!(dockerfile.contains("ADD ./src /work\n"));
    }

    #[test]
    fn unknown_stage_in_copy_from_errors() {
        let src = "\
FROM debian:bookworm
ADD --from=ghost /a /b
";
        let ast = parse(src).expect("parse");
        match dockerfile_from_ast(&ast) {
            Err(BuildError::UnknownStage(name)) => assert_eq!(name, "ghost"),
            other => panic!("expected UnknownStage, got {other:?}"),
        }
    }

    #[test]
    fn from_scratch_is_rejected_for_container_target() {
        let src = "FROM scratch\nROOTFS debian:bookworm\n";
        let ast = parse(src).expect("parse");
        match dockerfile_from_ast(&ast) {
            Err(BuildError::UnsupportedDirective { directive, .. }) => {
                assert_eq!(directive, "FROM scratch");
            }
            other => panic!("expected UnsupportedDirective, got {other:?}"),
        }
    }

    #[test]
    fn entrypoint_systemd_is_rejected_for_container_target() {
        let src = "FROM debian:bookworm\nENTRYPOINT systemd\n";
        let ast = parse(src).expect("parse");
        match dockerfile_from_ast(&ast) {
            Err(BuildError::UnsupportedDirective { directive, .. }) => {
                assert!(directive.contains("ENTRYPOINT"));
            }
            other => panic!("expected UnsupportedDirective, got {other:?}"),
        }
    }

    #[test]
    fn entrypoint_none_is_a_silent_pass() {
        let src = "FROM debian:bookworm\nENTRYPOINT none\n";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        // No ENTRYPOINT line should be emitted for `none`.
        assert!(!dockerfile.contains("ENTRYPOINT"));
    }

    #[test]
    fn runtime_config_directives_are_gated_on_docker_dispatch() {
        // Before #73 these silently degraded to LABELs; the in-image effect was
        // lost. The gate now refuses the lowering; the umf-engine path (#78)
        // will implement the real semantics and remove the gate.
        let cases = [
            ("HOSTNAME", "FROM debian:bookworm\nHOSTNAME myhost\n"),
            ("LOCALE", "FROM debian:bookworm\nLOCALE en_US.UTF-8\n"),
            ("TIMEZONE", "FROM debian:bookworm\nTIMEZONE Europe/Paris\n"),
            ("ENABLE", "FROM debian:bookworm\nENABLE nginx.service\n"),
            ("DISABLE", "FROM debian:bookworm\nDISABLE foo.service\n"),
            ("EXPOSE", "FROM debian:bookworm\nEXPOSE 80/tcp\n"),
        ];
        for (expected, src) in cases {
            let ast = parse(src).unwrap_or_else(|_| panic!("parse: {src:?}"));
            match dockerfile_from_ast(&ast) {
                Err(BuildError::DockerDispatchUnsupported { directive, .. }) => {
                    assert_eq!(directive, expected, "wrong directive name for src {src:?}");
                }
                Err(other) => panic!("expected DockerDispatchUnsupported, got {other:?}"),
                Ok(s) => panic!("expected error for {src:?}, got dockerfile: {s}"),
            }
        }
    }

    #[test]
    fn vanilla_container_recipe_still_lowers() {
        // Sanity: a recipe using only directives the docker frontend faithfully
        // honors continues to translate cleanly.
        let src = "\
FROM alpine:3.21
WORKDIR /work
ENV LANG=C.UTF-8
RUN echo hello > /tmp/hi
ADD nginx.conf /etc/nginx/nginx.conf
LABEL org.opencontainers.image.title=\"hi\"
ENTRYPOINT [\"/bin/sh\"]
";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        assert!(dockerfile.contains("FROM alpine:3.21"));
        assert!(dockerfile.contains("RUN echo hello > /tmp/hi"));
        assert!(dockerfile.contains("ADD nginx.conf /etc/nginx/nginx.conf"));
    }

    #[test]
    fn docker_dispatch_gate_points_at_offending_directive_span() {
        // The error carries the directive's source span so the CLI can
        // render it with ariadne later. Confirm the span covers the
        // EXPOSE line, not the FROM line above it.
        let src = "FROM debian:bookworm\nEXPOSE 80/tcp\n";
        let ast = parse(src).expect("parse");
        match dockerfile_from_ast(&ast) {
            Err(BuildError::DockerDispatchUnsupported { span, .. }) => {
                let snippet = &src[span.start..span.end];
                assert!(
                    snippet.starts_with("EXPOSE"),
                    "span should cover EXPOSE line, got {snippet:?}",
                );
            }
            other => panic!("expected DockerDispatchUnsupported, got {other:?}"),
        }
    }

    #[test]
    fn quote_dockerfile_escapes_specials() {
        assert_eq!(quote_dockerfile("plain"), "\"plain\"");
        assert_eq!(quote_dockerfile("a \"b\""), "\"a \\\"b\\\"\"");
        assert_eq!(quote_dockerfile("back\\slash"), "\"back\\\\slash\"");
    }

    #[test]
    fn label_directive_quotes_value() {
        let src = "FROM debian:bookworm\nLABEL maintainer=\"Anne O'Nyme\"\n";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        assert!(dockerfile.contains("LABEL maintainer=\"Anne O'Nyme\"\n"));
    }

    #[test]
    fn run_with_secret_mount_emits_mount_flag() {
        let src = "\
FROM debian:bookworm
RUN --mount=type=secret,id=signing-key,target=/run/secrets/sk cat /run/secrets/sk
";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        assert!(dockerfile.contains(
            "RUN --mount=type=secret,id=signing-key,target=/run/secrets/sk cat /run/secrets/sk",
        ));
    }

    #[test]
    fn run_with_secret_mount_target_omitted() {
        let src = "FROM debian:bookworm\nRUN --mount=type=secret,id=k cat /run/secrets/k\n";
        let ast = parse(src).expect("parse");
        let dockerfile = dockerfile_from_ast(&ast).expect("translate");
        assert!(dockerfile.contains("RUN --mount=type=secret,id=k cat /run/secrets/k"));
        assert!(!dockerfile.contains("target="));
    }

    #[test]
    fn run_with_multiple_mounts_emits_each() {
        // We don't currently parse multiple --mount on one RUN at the lexer
        // level — but the dockerfile generator handles it if the AST has
        // multiple. This is a forward-compat smoke test on the emitter.
        use umf_core::ast::{Run, RunCommand, RunMount, RunMountKind, Span, Spanned};
        use umf_core::types::{RecipePath, SecretId};
        let dummy = Span::new(0, 0);
        let run = Run {
            command: RunCommand::Shell(Spanned::new("echo hi".to_string(), dummy)),
            mounts: vec![
                RunMount {
                    kind: RunMountKind::Secret {
                        id: Spanned::new(SecretId::new("a").expect("valid id"), dummy),
                        target: None,
                    },
                    span: dummy,
                },
                RunMount {
                    kind: RunMountKind::Secret {
                        id: Spanned::new(SecretId::new("b").expect("valid id"), dummy),
                        target: Some(Spanned::new(
                            RecipePath::new("/tmp/b").expect("valid path"),
                            dummy,
                        )),
                    },
                    span: dummy,
                },
            ],
            span: dummy,
        };
        let mut out = String::new();
        emit_run(&mut out, &run).expect("emit_run");
        assert!(
            out.contains(
                "RUN --mount=type=secret,id=a --mount=type=secret,id=b,target=/tmp/b echo hi"
            ),
            "got {out:?}",
        );
    }

    // ── Docker-config → ImageConfig translation ─────────────────────────────

    #[test]
    fn config_from_docker_carries_history_entries() {
        // Shape Docker emits: `history` is an array next to `config` / `rootfs`,
        // not inside `config`. Entries may carry `empty_layer: true` (for
        // metadata-only steps) or omit it.
        let value = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {
                "Env": ["PATH=/usr/bin"],
                "Cmd": ["/bin/sh"]
            },
            "history": [
                {
                    "created": "2024-02-01T00:00:00Z",
                    "created_by": "/bin/sh -c #(nop) ADD file:abc in /"
                },
                {
                    "created": "2024-02-01T00:00:01Z",
                    "created_by": "/bin/sh -c apk add --no-cache curl"
                },
                {
                    "created": "2024-02-01T00:00:02Z",
                    "created_by": "/bin/sh -c #(nop) LABEL maintainer=upstream",
                    "empty_layer": true
                }
            ]
        });
        let cfg = config_from_docker_config_value(&value);
        assert_eq!(cfg.history.len(), 3);
        assert_eq!(
            cfg.history[0].created.as_deref(),
            Some("2024-02-01T00:00:00Z")
        );
        assert_eq!(
            cfg.history[1].created_by.as_deref(),
            Some("/bin/sh -c apk add --no-cache curl")
        );
        assert!(!cfg.history[0].empty_layer);
        assert!(!cfg.history[1].empty_layer);
        assert!(cfg.history[2].empty_layer);
    }

    #[test]
    fn config_from_docker_omits_history_when_absent() {
        let value = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {}
        });
        let cfg = config_from_docker_config_value(&value);
        assert!(cfg.history.is_empty());
    }

    // ── Auto-emitted OCI image annotations ──────────────────────────────────

    /// Fixed instant chosen for snapshot stability: Y2K, 2000-01-01T00:00:00Z.
    /// Same value verified independently in `civil_from_epoch_handles_y2k`.
    const FIXED_EPOCH: i64 = 946_684_800;

    fn dockerfile_at_fixed_time(src: &str) -> String {
        let ast = parse(src).expect("parse");
        dockerfile_from_ast_at(&ast, FIXED_EPOCH).expect("translate")
    }

    #[test]
    fn auto_mirrors_umf_author_to_oci_authors() {
        let df =
            dockerfile_at_fixed_time("FROM alpine:3.21\nLABEL org.imagilux.umf.author=alice\n");
        // Bundled `LABEL k1=v1 k2=v2 …` line — substring check excludes the
        // leading `LABEL ` because the auto-emitter writes a single LABEL
        // keyword for the whole bundle.
        assert!(df.contains("org.opencontainers.image.authors=\"alice\""));
    }

    #[test]
    fn auto_mirrors_umf_name_to_oci_title() {
        let df =
            dockerfile_at_fixed_time("FROM alpine:3.21\nLABEL org.imagilux.umf.name=webserver\n");
        assert!(df.contains("org.opencontainers.image.title=\"webserver\""));
    }

    #[test]
    fn auto_emits_full_mirror_set() {
        let df = dockerfile_at_fixed_time(
            "FROM alpine:3.21\n\
             LABEL org.imagilux.umf.description=\"hello world\"\n\
             LABEL org.imagilux.umf.vendor=Imagilux\n\
             LABEL org.imagilux.umf.licenses=Apache-2.0\n\
             LABEL org.imagilux.umf.url=https://example.com\n\
             LABEL org.imagilux.umf.source=https://github.com/imagilux/umf\n\
             LABEL org.imagilux.umf.version=\"0.1.0\"\n",
        );
        assert!(df.contains("org.opencontainers.image.description=\"hello world\""));
        assert!(df.contains("org.opencontainers.image.vendor=\"Imagilux\""));
        assert!(df.contains("org.opencontainers.image.licenses=\"Apache-2.0\""));
        assert!(df.contains("org.opencontainers.image.url=\"https://example.com\""));
        assert!(df.contains("org.opencontainers.image.source=\"https://github.com/imagilux/umf\""));
        assert!(df.contains("org.opencontainers.image.version=\"0.1.0\""));
    }

    #[test]
    fn user_oci_label_wins_over_mirror() {
        // Both the OCI key and the UMF mirror source are set — the explicit
        // OCI value should be the only one emitted (no auto duplicate).
        let df = dockerfile_at_fixed_time(
            "FROM alpine:3.21\n\
             LABEL org.imagilux.umf.author=alice\n\
             LABEL org.opencontainers.image.authors=bob\n",
        );
        assert!(df.contains("LABEL org.opencontainers.image.authors=\"bob\""));
        assert!(
            !df.contains("authors=\"alice\""),
            "user-explicit OCI label should win: {df}"
        );
    }

    #[test]
    fn authors_plural_takes_precedence_over_singular() {
        let df = dockerfile_at_fixed_time(
            "FROM alpine:3.21\n\
             LABEL org.imagilux.umf.author=alice\n\
             LABEL org.imagilux.umf.authors=team\n",
        );
        assert!(df.contains("org.opencontainers.image.authors=\"team\""));
        assert!(!df.contains("authors=\"alice\""));
    }

    #[test]
    fn auto_created_uses_fixed_timestamp() {
        let df = dockerfile_at_fixed_time("FROM alpine:3.21\n");
        assert!(
            df.contains("org.opencontainers.image.created=\"2000-01-01T00:00:00Z\""),
            "expected created annotation; got: {df}",
        );
    }

    #[test]
    fn user_created_wins_over_auto() {
        let df = dockerfile_at_fixed_time(
            "FROM alpine:3.21\n\
             LABEL org.opencontainers.image.created=\"1999-01-01T00:00:00Z\"\n",
        );
        assert!(df.contains("LABEL org.opencontainers.image.created=\"1999-01-01T00:00:00Z\""));
        // The auto value should not also be emitted.
        assert!(
            !df.contains("2000-01-01T00:00:00Z"),
            "user-explicit created should suppress auto emission: {df}"
        );
    }

    #[test]
    fn umf_created_mirrors_and_suppresses_auto_now() {
        // User-set `org.imagilux.umf.created` should mirror to the OCI key,
        // suppressing both the duplicate UMF line and the auto-current-time
        // emission.
        let df = dockerfile_at_fixed_time(
            "FROM alpine:3.21\n\
             LABEL org.imagilux.umf.created=\"2024-06-01T12:00:00Z\"\n",
        );
        assert!(df.contains("org.opencontainers.image.created=\"2024-06-01T12:00:00Z\""));
        assert!(!df.contains("org.imagilux.umf.created"));
        assert!(!df.contains("2000-01-01T00:00:00Z"));
    }

    #[test]
    fn no_mirror_emitted_when_umf_label_absent() {
        // No UMF labels at all → only the auto-created annotation should
        // appear, on a single bundled LABEL line.
        let df = dockerfile_at_fixed_time("FROM alpine:3.21\n");
        let oci_lines: Vec<&str> = df
            .lines()
            .filter(|l| l.contains("org.opencontainers.image."))
            .collect();
        assert_eq!(
            oci_lines.len(),
            1,
            "expected only one OCI label line; got: {oci_lines:?}"
        );
        assert!(oci_lines[0].contains(".image.created="));
    }

    // ── UMF/OCI label deduplication ─────────────────────────────────────────

    #[test]
    fn umf_label_with_oci_mirror_is_dropped_from_output() {
        let df =
            dockerfile_at_fixed_time("FROM alpine:3.21\nLABEL org.imagilux.umf.author=alice\n");
        assert!(
            !df.contains("org.imagilux.umf.author"),
            "UMF label with OCI mirror should not appear in the dockerfile: {df}"
        );
        assert!(df.contains("org.opencontainers.image.authors=\"alice\""));
    }

    #[test]
    fn umf_label_without_oci_equivalent_is_kept() {
        // `org.imagilux.umf.custom` has no OCI counterpart — pass through.
        let df = dockerfile_at_fixed_time("FROM alpine:3.21\nLABEL org.imagilux.umf.custom=foo\n");
        assert!(df.contains("LABEL org.imagilux.umf.custom=\"foo\""));
    }

    #[test]
    fn auto_emitted_oci_labels_are_one_per_line() {
        // Each auto-emitted OCI label gets its own `LABEL` line — registry
        // UIs surface each one as a separate history entry, which is what
        // makes per-label values discoverable in the layer listing.
        let df = dockerfile_at_fixed_time(
            "FROM alpine:3.21\n\
             LABEL org.imagilux.umf.author=alice\n\
             LABEL org.imagilux.umf.name=svc\n\
             LABEL org.imagilux.umf.description=desc\n\
             LABEL org.imagilux.umf.vendor=v\n\
             LABEL org.imagilux.umf.licenses=Apache-2.0\n",
        );
        let oci_label_lines: Vec<&str> = df
            .lines()
            .filter(|l| l.starts_with("LABEL ") && l.contains("org.opencontainers.image."))
            .collect();
        // 5 mirrored slots + 1 auto-created = 6 individual lines.
        assert_eq!(
            oci_label_lines.len(),
            6,
            "expected one LABEL line per auto-emitted OCI annotation; got: {oci_label_lines:?}"
        );
        // Each line carries exactly one OCI key — no multi-key bundling.
        // (Values may legally contain `=`, e.g. URLs, so we count the key
        // prefix rather than `=` characters.)
        for line in &oci_label_lines {
            let key_count = line.matches("org.opencontainers.image.").count();
            assert_eq!(
                key_count, 1,
                "expected one OCI key per LABEL line; got: {line}"
            );
        }
    }

    #[test]
    fn civil_from_epoch_handles_epoch_zero() {
        assert_eq!(civil_from_epoch(0), (1970, 1, 1, 0, 0, 0));
    }

    #[test]
    fn civil_from_epoch_handles_y2k() {
        // 2000-01-01T00:00:00Z = 946_684_800
        assert_eq!(civil_from_epoch(946_684_800), (2000, 1, 1, 0, 0, 0));
    }

    #[test]
    fn civil_from_epoch_handles_leap_year_feb_29() {
        // 2024-02-29T12:34:56Z = 1_709_210_096
        assert_eq!(civil_from_epoch(1_709_210_096), (2024, 2, 29, 12, 34, 56));
    }

    #[test]
    fn format_iso8601_utc_pads_zeros() {
        assert_eq!(format_iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_iso8601_utc(1_709_210_096), "2024-02-29T12:34:56Z");
    }
}
