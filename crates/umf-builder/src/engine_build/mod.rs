//! Engine-backed container build.
//!
//! Walks an AST `Stage` (or sequence of stages) directly, lowering
//! each directive into `umf-engine` + `umf-oci` calls. Produces an
//! OCI image in `layout` under the requested ref — fully in-process,
//! no external container-build dependency.
//!
//! ## Per-stage pipeline
//!
//! 1. Pull the `FROM` image into the layout (skipped if already cached
//!    locally — see the private `base_image::pull_into_layout`).
//! 2. Read the base image's manifest + image-config; seed the
//!    in-progress [`ImageConfig`](umf_oci::image::ImageConfig) from it.
//! 3. Prepare a [`Bundle`] with the FROM rootfs unpacked.
//! 4. For each directive:
//!    - **RUN** — stacked overlay (lower = previous uppers + base
//!      rootfs, upper = fresh), execute via [`LibcontainerRuntime`],
//!      persist the upper-dir, package it as a [`LayerSource`](umf_oci::image::LayerSource).
//!    - **ADD** (local) — copy from `context_dir` into a synthesised
//!      upper-dir; package as a [`LayerSource`](umf_oci::image::LayerSource).
//!    - **ADD --from=&lt;stage&gt;** — materialise the producing stage's
//!      rootfs (via [`Bundle::from_image`](umf_engine::bundle::Bundle::from_image) against the stage's
//!      internal layout ref) and copy the requested path into a
//!      fresh upper-dir.
//!    - **WORKDIR / USER / ENV / ARG / SHELL / LABEL / ENTRYPOINT** —
//!      mutate `ImageConfig` in place, no layer.
//!    - **EXPOSE** — image-config `ExposedPorts`.
//!    - **HOSTNAME / LOCALE / TIMEZONE** — synthesised single-file
//!      layer via [`crate::runtime_writer`].
//!    - **ENABLE / DISABLE** — queued, then materialised as a final
//!      synthesised layer once `ENTRYPOINT`'s init system is known.
//! 5. Emit a final OCI image carrying the base image's layer chain,
//!    the newly-created layers (one per RUN/ADD), and the mutated
//!    image-config.
//!
//! ## Multi-stage orchestration
//!
//! Stages execute in AST order. Each non-final stage is emitted under
//! a deterministic internal ref (`umf-build/stage-N:internal`) so the
//! next stage's `ADD --from` can read its rootfs. Cross-stage refs
//! must point *backwards*: a forward reference, an unknown name, or a
//! self-reference produces an explicit pre-flight diagnostic
//! ([`EngineBuildError::AddFromForwardReference`] /
//! [`AddFromUnknownStage`](EngineBuildError::AddFromUnknownStage) /
//! [`AddFromSelf`](EngineBuildError::AddFromSelf)). The final stage
//! emits under the user-supplied `final_ref`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing::{debug, info};
use umf_core::architecture::Architecture;
use umf_core::ast::{Ast, Directive, FromSource};
use umf_engine::backends::LibcontainerRuntime;
use umf_engine::bundle::{Bundle, BundleOptions, LayerStrategy};
use umf_engine::error::EngineError;
use umf_oci::image::emit_image;
use umf_oci::registry::ImageLayout;
use umf_oci::registry::error::RegistryError;

use oci_client::manifest::ImageIndexEntry;
use tempfile::TempDir;

mod base_image;
mod cache;
mod directives;
mod secrets;
mod state;
mod units;
mod util;

use base_image::{pull_into_layout, resolve_base_image};
use cache::StepCache;
use directives::{BuildCtx, StepFlow, apply_directive, classify_directive, describe_directive};
use secrets::resolve_secrets;
use state::BuildState;
use units::materialise_pending_units;

// Public re-exports — preserve the `umf_builder::engine_build::*` API
// surface after splitting definitions into submodules.
pub use secrets::{SecretInput, SecretSource};

// ── Public API ──────────────────────────────────────────────────────────────

/// Options the caller can override.
#[derive(Debug, Clone, Default)]
pub struct EngineBuildOptions {
    /// Target CPU architecture for the container build, from the CLI's
    /// `--platform` flag (Buildx convention). Defaults to the build host's
    /// architecture (via [`Architecture::default`]). Selects the manifest
    /// from a multi-arch base image index, is recorded as the emitted
    /// image's OCI `architecture`, and is folded into the RUN / ADD cache
    /// keys so a layout reused across arches can't cross-contaminate.
    pub architecture: Architecture,
    /// libcontainer state-root override. `None` ⇒ a per-build tempdir,
    /// cleaned up automatically. Operators only set this for diagnostics
    /// (peeking at runtime state directly).
    pub state_root: Option<PathBuf>,
    /// Build-time secrets exposed to `RUN --mount=type=secret` steps by
    /// matching `id`. Resolved once per build; missing references
    /// produce a clear pre-flight error.
    pub secrets: Vec<SecretInput>,
    /// Optional [`umf_engine::BuildHook`] that the engine calls before
    /// and after each directive. `None` (the default) installs the
    /// [`umf_engine::NoopHook`]. The `umf debug build` CLI installs an
    /// interactive REPL hook; tests can install programmatic hooks.
    pub hook: Option<umf_engine::SharedHook>,
}

/// Errors produced by the engine-backed builder.
#[derive(Debug, Error)]
pub enum EngineBuildError {
    /// [`build_single_stage`] was given a multi-stage AST. The
    /// wrapper is for callers that want to assert single-stage; use
    /// [`build`] for multi-stage recipes.
    #[error("`build_single_stage` got a multi-stage AST — call `build` for multi-stage recipes")]
    MultiStageNotSupported,

    /// `FROM scratch` is not handled by the engine yet — there's
    /// nothing to unpack.
    #[error("FROM scratch is not supported yet — use a non-scratch base image")]
    FromScratchNotSupported,

    /// `ADD <oci-ref>` (an external OCI image as a source) on the container
    /// target. Supported only for the bootable target so far, where it supplies
    /// the base userland; on a container build use a `FROM <image>` base or a
    /// `--from=<stage>` cross-stage copy instead.
    #[error(
        "ADD {image} (an OCI image source) is not yet supported on the container target — \
        use a base image or `--from=<stage>`"
    )]
    AddOciSourceUnsupported {
        /// The image reference the directive asked for.
        image: String,
    },

    /// `ADD <url>` source — not yet supported by the engine.
    ///
    /// (Git-URL ADD lands in a follow-up; for now use a local path or
    /// pre-fetch the content with a separate tool.)
    #[error("ADD with a URL source is not yet supported — use a local path")]
    AddUrlNotSupported,

    /// `ADD --from=<name>` references a stage name that hasn't been
    /// declared anywhere in the AST.
    #[error("ADD --from={stage} references an undefined stage")]
    AddFromUnknownStage {
        /// The stage name the directive asked for.
        stage: String,
    },

    /// `ADD --from=<name>` references a stage that's declared *later*
    /// in the AST. UMF requires backward references only; a forward
    /// ref would either be a typo or a cycle.
    #[error(
        "ADD --from={stage} references a stage declared later in the recipe — \
        cross-stage references must point at a prior stage"
    )]
    AddFromForwardReference {
        /// The stage name the directive asked for.
        stage: String,
    },

    /// `ADD --from=<name>` where `<name>` is the consumer stage's own
    /// name. Trivial cycle.
    #[error("ADD --from={stage} references the stage itself — that's a trivial cycle")]
    AddFromSelf {
        /// The stage's own name.
        stage: String,
    },

    /// `ENABLE`/`DISABLE` requires an init-system `ENTRYPOINT` (`systemd`
    /// or `openrc`). The stage either didn't set one or set a binary /
    /// `none` ENTRYPOINT — there's no init to enable units against.
    #[error(
        "{directive} {unit}: no init system declared in this stage \
        (ENABLE/DISABLE requires `ENTRYPOINT systemd` or `ENTRYPOINT openrc`)"
    )]
    EnableWithoutInit {
        /// The directive that triggered the error (`ENABLE` or `DISABLE`).
        directive: &'static str,
        /// The unit name the directive asked about.
        unit: String,
    },

    /// `RUN --mount=type=secret,id=<id>` referenced an id that wasn't
    /// supplied to the build via `--secret`.
    #[error("RUN --mount=type=secret references id `{0}` but no matching --secret was supplied")]
    MissingSecret(String),

    /// Failed to read a secret source — file unreadable or env var
    /// unset.
    #[error("secret `{id}`: {reason}")]
    SecretResolution {
        /// Which secret id failed to resolve.
        id: String,
        /// Human-readable reason.
        reason: String,
    },

    /// ADD source not found on disk relative to the build context.
    #[error("ADD source `{path}` not found relative to the build context `{context}`")]
    AddSourceNotFound {
        /// What the recipe asked for.
        path: String,
        /// Build-context directory we resolved against.
        context: String,
    },

    /// An ADD source or destination path contains a `..` component that would
    /// escape its containment root (the build context, a producing stage's
    /// rootfs, or the consumer's upper-dir). Rejected to prevent arbitrary
    /// host-file reads into a layer and out-of-tree writes.
    #[error("ADD {kind} `{path}` escapes its containment root: `..` components are not allowed")]
    AddPathTraversal {
        /// Which side of the ADD was offending: `"source"` or `"destination"`.
        kind: &'static str,
        /// The offending path exactly as written in the recipe.
        path: String,
    },

    /// A RUN step exited non-zero. Carries the exit code and a short
    /// excerpt of the failing command for the diagnostic.
    #[error("RUN step `{summary}` exited with status {code}")]
    RunFailed {
        /// Exit code (`-1` ⇒ killed by signal).
        code: i32,
        /// Short rendering of the command, for the error message.
        summary: String,
    },

    /// The `FROM` base resolved to a multi-arch image index that carries
    /// no manifest for the requested `--platform` architecture. We refuse
    /// to fall back to an arbitrary arch: a `linux/arm64` build must not
    /// silently use the amd64 manifest.
    #[error(
        "no manifest for platform linux/{arch} in the base image index \
        (the FROM image does not publish that architecture)"
    )]
    NoManifestForPlatform {
        /// OCI-shorthand arch that was requested (`amd64` / `arm64`).
        arch: String,
    },

    /// The base image's manifest references more layers than its
    /// image-config has `diff_ids` for — corrupt or malformed.
    #[error("base image manifest / config disagree: {layers} layers vs {diff_ids} diff_ids")]
    BaseImageLayerCountMismatch {
        /// Layer descriptors on the manifest.
        layers: usize,
        /// `rootfs.diff_ids` entries on the image-config.
        diff_ids: usize,
    },

    /// Wraps a `umf_engine` runtime error.
    #[error(transparent)]
    Engine(#[from] EngineError),

    /// Wraps a `umf_oci` registry / layout error.
    #[error(transparent)]
    Registry(#[from] RegistryError),

    /// Reference parse failure (e.g. `--tag`).
    #[error("invalid OCI reference `{0}`: {1}")]
    InvalidReference(String, String),

    /// Filesystem error during ADD / bundle / layer staging.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),

    /// JSON encode/decode of an OCI document.
    #[error("OCI document: {0}")]
    Json(#[from] serde_json::Error),
}

/// Build the recipe and emit the result under `final_ref` in `layout`.
///
/// Walks `ast.stages` in order. Each non-final stage emits an internal
/// OCI image at `umf-build/stage-N:internal`; the final stage emits
/// under `final_ref`. Cross-stage `ADD --from=<name>` reads from the
/// producer stage's rootfs (which must be a previously-declared stage).
///
/// `context_dir` is the recipe file's parent — local-source `ADD`
/// destinations resolve against it. `options.secrets` are materialised
/// once up front and bind-mounted into RUN steps that reference them
/// via `RUN --mount=type=secret,id=<id>`.
///
/// # Errors
/// See [`EngineBuildError`]. Common cases:
/// - [`EngineBuildError::FromScratchNotSupported`] — `FROM scratch` not yet handled.
/// - [`EngineBuildError::AddFromUnknownStage`] / [`EngineBuildError::AddFromForwardReference`] / [`EngineBuildError::AddFromSelf`]
///   — invalid cross-stage `ADD --from`.
/// - [`EngineBuildError::MissingSecret`] — RUN referenced a secret id not supplied via `options.secrets`.
/// - [`EngineBuildError::RunFailed`] — a RUN step exited non-zero.
#[tracing::instrument(
        level = "info",
        name = "umf.engine.build",
    skip(layout, context_dir, ast, options),
    fields(
        final_ref = %final_ref,
        stages = ast.stages.len(),
        context = %context_dir.display(),
    )
)]
pub async fn build(
    layout: &ImageLayout,
    context_dir: &Path,
    ast: &Ast,
    final_ref: &str,
    options: &EngineBuildOptions,
) -> Result<ImageIndexEntry, EngineBuildError> {
    if ast.stages.is_empty() {
        return Err(EngineBuildError::Engine(EngineError::runtime(
            "AST has no stages",
            None,
        )));
    }

    // Pre-check: each ADD --from must reference a *previously declared*
    // stage. Since we walk stages in AST order, a forward reference is
    // a backward-cycle in disguise and means the AST is malformed. We
    // surface the diagnostic eagerly so the caller doesn't waste
    // execution on the producer stages first.
    let names_in_order: Vec<Option<String>> = ast
        .stages
        .iter()
        .map(|s| s.name.as_ref().map(|n| n.value.as_str().to_string()))
        .collect();
    let mut seen_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (stage_idx, stage) in ast.stages.iter().enumerate() {
        for directive in &stage.directives {
            if let Directive::Add(add) = directive
                && let Some(from) = add.from.as_ref()
            {
                let target = from.value.as_str();
                if !seen_names.contains(target) {
                    let exists_later = names_in_order[stage_idx + 1..]
                        .iter()
                        .any(|n| n.as_deref() == Some(target));
                    let exists_self = names_in_order[stage_idx]
                        .as_deref()
                        .is_some_and(|n| n == target);
                    return Err(if exists_self {
                        EngineBuildError::AddFromSelf {
                            stage: target.to_string(),
                        }
                    } else if exists_later {
                        EngineBuildError::AddFromForwardReference {
                            stage: target.to_string(),
                        }
                    } else {
                        EngineBuildError::AddFromUnknownStage {
                            stage: target.to_string(),
                        }
                    });
                }
            }
        }
        if let Some(name) = &names_in_order[stage_idx] {
            seen_names.insert(name.clone());
        }
    }

    // Shared libcontainer state directory across stages.
    let state_tempdir = if options.state_root.is_none() {
        Some(TempDir::new()?)
    } else {
        None
    };
    let state_root_path: PathBuf = match &options.state_root {
        Some(p) => p.clone(),
        None => state_tempdir
            .as_ref()
            .map(|td| td.path().to_path_buf())
            .unwrap_or_else(|| PathBuf::from("/run/umf-engine")),
    };
    let runtime = LibcontainerRuntime::new(&state_root_path)?;

    // Materialise build-time secrets once, up front. Each
    // `RUN --mount=type=secret,id=<id>` step looks the id up in this
    // bag at execution time. Drop guards in `ResolvedSecrets` clean up
    // env-sourced tempfiles when this function returns.
    let secrets = resolve_secrets(&options.secrets)?;

    // Walk stages in AST order. Each non-final stage emits an internal
    // OCI image into the layout under a deterministic temp ref so the
    // next stage's `ADD --from` can read its rootfs back. The last
    // stage emits under the user-supplied `final_ref`.
    let cache = StepCache::for_layout(layout);
    let mut produced: BTreeMap<String, String> = BTreeMap::new();
    let mut last_entry: Option<ImageIndexEntry> = None;

    for (i, stage) in ast.stages.iter().enumerate() {
        let is_last = i + 1 == ast.stages.len();
        let stage_ref = if is_last {
            final_ref.to_string()
        } else {
            format!("umf-build/stage-{i}:internal")
        };
        // Scope `ctx` so its immutable borrow of `produced` ends before the
        // `produced.insert` below.
        let entry = {
            let ctx = BuildCtx {
                runtime: &runtime,
                layout,
                cache: &cache,
                secrets: &secrets,
                context_dir,
                produced: &produced,
                architecture: options.architecture,
            };
            build_one_stage(
                &ctx,
                stage,
                &stage_ref,
                options.hook.as_ref(),
                i + 1,
                ast.stages.len(),
            )
            .await?
        };
        if let Some(name) = stage.name.as_ref() {
            produced.insert(name.value.as_str().to_string(), stage_ref.clone());
        }
        last_entry = Some(entry);
    }

    last_entry
        .ok_or_else(|| EngineBuildError::Engine(EngineError::runtime("no stages built", None)))
}

/// Single-stage convenience wrapper kept for backwards compatibility.
/// Equivalent to [`build`] but explicitly errors if the AST has more
/// than one stage — useful for callers that want to assert the
/// recipe is single-stage before invoking the engine.
///
/// # Errors
/// [`EngineBuildError::MultiStageNotSupported`] if the AST has more than
/// one stage; otherwise propagates the error from [`build`].
pub async fn build_single_stage(
    layout: &ImageLayout,
    context_dir: &Path,
    ast: &Ast,
    final_ref: &str,
    options: &EngineBuildOptions,
) -> Result<ImageIndexEntry, EngineBuildError> {
    if ast.stages.len() > 1 {
        return Err(EngineBuildError::MultiStageNotSupported);
    }
    build(layout, context_dir, ast, final_ref, options).await
}

#[tracing::instrument(
        level = "info",
        name = "umf.engine.build.stage",
    skip(ctx, stage, hook),
    fields(stage_ref = %stage_ref, directives = stage.directives.len())
)]
async fn build_one_stage(
    ctx: &BuildCtx<'_>,
    stage: &umf_core::ast::Stage,
    stage_ref: &str,
    hook: Option<&umf_engine::SharedHook>,
    stage_index: usize,
    stage_total: usize,
) -> Result<ImageIndexEntry, EngineBuildError> {
    let layout = ctx.layout;
    let from_ref_str = match &stage.from.source {
        FromSource::Scratch => return Err(EngineBuildError::FromScratchNotSupported),
        FromSource::Reference(spanned) => spanned.value.as_str().to_string(),
    };

    info!(from = %from_ref_str, stage_ref = %stage_ref, "engine build: stage starting");
    let canonical_from = pull_into_layout(layout, &from_ref_str).await?;

    let bundle_opts = BundleOptions {
        hostname: "umf-build".to_string(),
        rootless: false,
        host_uid: 0,
        host_gid: 0,
        layer_strategy: LayerStrategy::from_env(),
        architecture: ctx.architecture,
    };
    let step_total = u32::try_from(stage.directives.len()).unwrap_or(u32::MAX);

    // Build the stage with the step cache enabled. If a RUN misses the cache
    // after an earlier step was adopted from it, the overlay lower stack is
    // incomplete (see `BuildState::adopted_from_cache`); we discard the attempt
    // and rebuild with cache *lookups* disabled so every step re-executes
    // against a correct overlay. Stores stay on, so the cache repopulates and
    // the next identical build is an all-hit fast path. At most one rebuild.
    let mut lookup_cache = true;
    let mut state = loop {
        let base = resolve_base_image(layout, &canonical_from, ctx.architecture)?;
        let mut bundle = Bundle::from_image(layout, &canonical_from, &bundle_opts)?;
        let mut state = BuildState::new(base);
        let mut rebuild_without_cache = false;
        let mut step_n: u32 = 0;

        for directive in &stage.directives {
            step_n += 1;
            if let Some(h) = hook {
                let info = umf_engine::StepInfo {
                    stage_index,
                    stage_total,
                    step_index: step_n,
                    step_total,
                    kind: classify_directive(directive),
                    description: describe_directive(directive),
                };
                if matches!(h.before_step(&info), umf_engine::HookAction::Abort) {
                    return Err(EngineBuildError::Engine(EngineError::BuildAborted {
                        stage_index,
                        step_index: step_n,
                    }));
                }
            }
            let flow = apply_directive(
                ctx,
                &mut state,
                &mut bundle,
                directive,
                step_n,
                lookup_cache,
            )?;
            if matches!(flow, StepFlow::RebuildWithoutCache) {
                rebuild_without_cache = true;
                break;
            }
            if let Some(h) = hook {
                let info = umf_engine::StepInfo {
                    stage_index,
                    stage_total,
                    step_index: step_n,
                    step_total,
                    kind: classify_directive(directive),
                    description: describe_directive(directive),
                };
                h.after_step(&info);
            }
        }

        if rebuild_without_cache {
            debug!(
                stage_ref = %stage_ref,
                "engine build: partial cache hit would build on an incomplete overlay; rebuilding stage without cache lookups"
            );
            lookup_cache = false;
            continue;
        }
        break state;
    };

    // Materialise any queued ENABLE/DISABLE actions as a final
    // synthesised layer — done now so the init-system check has the
    // full ENTRYPOINT picture for the stage.
    materialise_pending_units(&mut state)?;

    let final_config = state.finalise_image_config();
    let final_layers = state.assemble_layer_chain()?;

    info!(
        layers = final_layers.len(),
        ref_name = stage_ref,
        "engine build: emitting stage image"
    );
    let entry = emit_image(layout, &final_layers, &final_config, stage_ref)?;
    Ok(entry)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use umf_parser::parse;

    #[tokio::test]
    async fn build_single_stage_rejects_multi_stage_input() {
        let src = "FROM alpine:3.21\nRUN echo a\n\nFROM scratch\nRUN echo b\n";
        let ast = parse(src).expect("parse");
        let layout_dir = TempDir::new().unwrap();
        let layout = ImageLayout::init(layout_dir.path()).unwrap();
        let err = build_single_stage(
            &layout,
            std::path::Path::new("."),
            &ast,
            "example.invalid/x:1",
            &EngineBuildOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, EngineBuildError::MultiStageNotSupported),
            "expected MultiStageNotSupported, got {err:?}",
        );
    }

    #[tokio::test]
    async fn add_from_unknown_stage_is_rejected() {
        // ADD --from=builder references nothing.
        let src = "FROM alpine:3.21\nADD --from=builder /a /b\n";
        let ast = parse(src).expect("parse");
        let layout_dir = TempDir::new().unwrap();
        let layout = ImageLayout::init(layout_dir.path()).unwrap();
        let err = build(
            &layout,
            std::path::Path::new("."),
            &ast,
            "example.invalid/x:1",
            &EngineBuildOptions::default(),
        )
        .await
        .unwrap_err();
        match err {
            EngineBuildError::AddFromUnknownStage { stage } => {
                assert_eq!(stage, "builder");
            }
            other => panic!("expected AddFromUnknownStage, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn add_from_forward_reference_is_rejected() {
        // Stage 1 (unnamed) references "builder" — which is declared LATER
        // as the second stage. Should error before any execution.
        let src = "\
FROM alpine:3.21
ADD --from=builder /work/output /usr/local/bin/app

FROM debian:bookworm AS builder
RUN make
";
        let ast = parse(src).expect("parse");
        let layout_dir = TempDir::new().unwrap();
        let layout = ImageLayout::init(layout_dir.path()).unwrap();
        let err = build(
            &layout,
            std::path::Path::new("."),
            &ast,
            "example.invalid/x:1",
            &EngineBuildOptions::default(),
        )
        .await
        .unwrap_err();
        match err {
            EngineBuildError::AddFromForwardReference { stage } => {
                assert_eq!(stage, "builder");
            }
            other => panic!("expected AddFromForwardReference, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn add_from_self_reference_is_rejected() {
        let src = "\
FROM debian:bookworm AS builder
ADD --from=builder /work/output /usr/local/bin/app
";
        let ast = parse(src).expect("parse");
        let layout_dir = TempDir::new().unwrap();
        let layout = ImageLayout::init(layout_dir.path()).unwrap();
        let err = build(
            &layout,
            std::path::Path::new("."),
            &ast,
            "example.invalid/x:1",
            &EngineBuildOptions::default(),
        )
        .await
        .unwrap_err();
        match err {
            EngineBuildError::AddFromSelf { stage } => {
                assert_eq!(stage, "builder");
            }
            other => panic!("expected AddFromSelf, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn from_scratch_is_rejected() {
        let src = "FROM scratch\nLABEL k=v\n";
        let ast = parse(src).expect("parse");
        let layout_dir = TempDir::new().unwrap();
        let layout = ImageLayout::init(layout_dir.path()).unwrap();
        let err = build_single_stage(
            &layout,
            std::path::Path::new("."),
            &ast,
            "example.invalid/x:1",
            &EngineBuildOptions::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, EngineBuildError::FromScratchNotSupported),
            "expected FromScratchNotSupported, got {err:?}",
        );
    }
}
