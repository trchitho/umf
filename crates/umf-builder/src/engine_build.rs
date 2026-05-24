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
//!    locally — see [`pull_into_layout`]).
//! 2. Read the base image's manifest + image-config; seed the
//!    in-progress [`ImageConfig`] from it.
//! 3. Prepare a [`Bundle`] with the FROM rootfs unpacked.
//! 4. For each directive:
//!    - **RUN** — stacked overlay (lower = previous uppers + base
//!      rootfs, upper = fresh), execute via [`LibcontainerRuntime`],
//!      persist the upper-dir, package it as a [`LayerSource`].
//!    - **ADD** (local) — copy from `context_dir` into a synthesised
//!      upper-dir; package as a [`LayerSource`].
//!    - **ADD --from=&lt;stage&gt;** — materialise the producing stage's
//!      rootfs (via [`Bundle::from_image`] against the stage's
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
use std::time::SystemTime;

use bytes::Bytes;
use oci_client::manifest::OciImageManifest;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use thiserror::Error;
use tracing::{debug, info};
use umf_core::ast::{
    Add, AddSource, Ast, Directive, Disable, Enable, EntrypointInit, Env, Expose, ExposeProtocol,
    FromSource, Hostname, Label, Locale, Run, RunCommand, Shell, ShellKind, Timezone, User,
    Workdir,
};
use umf_core::l0::L0Kind;
use umf_engine::backends::LibcontainerRuntime;
use umf_engine::bundle::{Bundle, BundleOptions};
use umf_engine::error::EngineError;
use umf_engine::overlay::{Overlay, PersistedUpper};
use umf_engine::runtime::{ContainerRuntime, RunSpec};
use umf_oci::image::{ContainerConfig, HistoryEntry, ImageConfig, LayerSource, emit_image};
use umf_oci::registry::error::RegistryError;
use umf_oci::registry::layout::sha256_digest;
use umf_oci::registry::{
    CredentialOverride, ImageLayout, Reference, RegistryClient, resolve_auth_for,
};

use oci_client::manifest::ImageIndexEntry;

// ── Public API ──────────────────────────────────────────────────────────────

/// Options the caller can override.
#[derive(Debug, Clone, Default)]
pub struct EngineBuildOptions {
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

/// A build-time secret: identified by an id and sourced from a file
/// or an environment variable. Matched at execution time against the
/// `id` on a `RUN --mount=type=secret,id=<id>` mount.
#[derive(Debug, Clone)]
pub struct SecretInput {
    /// Id matched against the `RUN --mount=type=secret,id=<id>` field.
    pub id: String,
    /// Where to read the secret's content from at build time.
    pub source: SecretSource,
}

/// Where a [`SecretInput`]'s bytes come from.
#[derive(Debug, Clone)]
pub enum SecretSource {
    /// Path to a file on the host.
    File(PathBuf),
    /// Name of an environment variable whose value is the secret.
    Env {
        /// The env-var name to read.
        name: String,
    },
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

    /// A boot-chain directive made it past the parser; the engine
    /// targets the container artifact only.
    #[error(
        "{directive} is a boot-chain directive (VM / bootc / unikernel) and is not valid \
        for the container target"
    )]
    BootChainDirective {
        /// Name of the directive that was rejected.
        directive: &'static str,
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

    /// A RUN step exited non-zero. Carries the exit code and a short
    /// excerpt of the failing command for the diagnostic.
    #[error("RUN step `{summary}` exited with status {code}")]
    RunFailed {
        /// Exit code (`-1` ⇒ killed by signal).
        code: i32,
        /// Short rendering of the command, for the error message.
        summary: String,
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

/// Materialised, build-lifetime bag of secret bytes.
///
/// File-sourced secrets stay where they are on disk; env-sourced secrets
/// get written to a `tempfile::NamedTempFile` whose drop guard lives
/// here so the file vanishes when the build ends. Either way the
/// host-side path is stable for the build's lifetime.
struct ResolvedSecrets {
    /// Drop guards for env-sourced tempfiles. Empty when no `--secret
    /// id=…,env=…` was supplied.
    _tempfiles: Vec<tempfile::NamedTempFile>,
    /// `id → host_path` lookup. `host_path` is either the file source's
    /// original path or the env-tempfile's path.
    by_id: BTreeMap<String, PathBuf>,
}

impl ResolvedSecrets {
    fn host_path_for(&self, id: &str) -> Option<&Path> {
        self.by_id.get(id).map(PathBuf::as_path)
    }
}

/// Resolve every secret input into a host-side path the engine can
/// bind-mount. Env-sourced secrets land in a `NamedTempFile` whose
/// permissions are 0600 (owner-only); file-sourced secrets are used
/// in place (the caller is responsible for the file's permissions).
fn resolve_secrets(inputs: &[SecretInput]) -> Result<ResolvedSecrets, EngineBuildError> {
    let mut tempfiles: Vec<tempfile::NamedTempFile> = Vec::with_capacity(inputs.len());
    let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
    for input in inputs {
        match &input.source {
            SecretSource::File(p) => {
                if !p.exists() {
                    return Err(EngineBuildError::SecretResolution {
                        id: input.id.clone(),
                        reason: format!("source file `{}` does not exist", p.display()),
                    });
                }
                by_id.insert(input.id.clone(), p.clone());
            }
            SecretSource::Env { name } => {
                let value =
                    std::env::var(name).map_err(|_| EngineBuildError::SecretResolution {
                        id: input.id.clone(),
                        reason: format!("environment variable `{name}` is not set"),
                    })?;
                let mut tf = tempfile::NamedTempFile::new()?;
                use std::io::Write as _;
                use std::os::unix::fs::PermissionsExt as _;
                std::fs::set_permissions(tf.path(), std::fs::Permissions::from_mode(0o600))?;
                tf.write_all(value.as_bytes())?;
                tf.flush()?;
                by_id.insert(input.id.clone(), tf.path().to_path_buf());
                tempfiles.push(tf);
            }
        }
    }
    Ok(ResolvedSecrets {
        _tempfiles: tempfiles,
        by_id,
    })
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
        let entry = build_one_stage(
            layout,
            context_dir,
            stage,
            &produced,
            &stage_ref,
            &runtime,
            &cache,
            &secrets,
            options.hook.as_ref(),
            i + 1,
            ast.stages.len(),
        )
        .await?;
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

#[allow(clippy::too_many_arguments)]
#[tracing::instrument(
        level = "info",
        name = "umf.engine.build.stage",
    skip(layout, context_dir, stage, produced, runtime, cache, secrets, hook),
    fields(stage_ref = %stage_ref, directives = stage.directives.len())
)]
async fn build_one_stage(
    layout: &ImageLayout,
    context_dir: &Path,
    stage: &umf_core::ast::Stage,
    produced: &BTreeMap<String, String>,
    stage_ref: &str,
    runtime: &LibcontainerRuntime,
    cache: &StepCache,
    secrets: &ResolvedSecrets,
    hook: Option<&umf_engine::SharedHook>,
    stage_index: usize,
    stage_total: usize,
) -> Result<ImageIndexEntry, EngineBuildError> {
    let from_ref_str = match &stage.from.source {
        FromSource::Scratch => return Err(EngineBuildError::FromScratchNotSupported),
        FromSource::Reference(spanned) => spanned.value.as_str().to_string(),
    };

    info!(from = %from_ref_str, stage_ref = %stage_ref, "engine build: stage starting");
    let canonical_from = pull_into_layout(layout, &from_ref_str).await?;

    let base = resolve_base_image(layout, &canonical_from)?;

    let bundle_opts = BundleOptions {
        hostname: "umf-build".to_string(),
        rootless: false,
        host_uid: 0,
        host_gid: 0,
    };
    let mut bundle = Bundle::from_image(layout, &canonical_from, &bundle_opts)?;

    let mut state = BuildState::new(base);
    let mut step_n: u32 = 0;
    let step_total = u32::try_from(stage.directives.len()).unwrap_or(u32::MAX);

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
        apply_directive(
            &mut state,
            directive,
            context_dir,
            &mut bundle,
            runtime,
            step_n,
            layout,
            cache,
            produced,
            secrets,
        )?;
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

// ── Build state ─────────────────────────────────────────────────────────────

/// What we know about the base image after resolving FROM.
struct BaseImage {
    /// Layer descriptors + per-descriptor diff_ids, in manifest order.
    layers: Vec<LayerSource>,
    /// Parsed image-config we'll inherit from.
    config: ImageConfig,
}

/// Init system selected by the stage's ENTRYPOINT, when applicable.
/// Drives `ENABLE`/`DISABLE` unit-symlink generation.
#[derive(Debug, Clone, Copy)]
enum InitSystem {
    /// systemd (`ENTRYPOINT systemd`).
    Systemd,
    /// OpenRC (`ENTRYPOINT openrc`).
    OpenRc,
}

/// Pending `ENABLE`/`DISABLE` action — applied at end of stage once
/// the init system is known.
#[derive(Debug, Clone)]
struct UnitAction {
    op: UnitOp,
    unit: String,
}

#[derive(Debug, Clone, Copy)]
enum UnitOp {
    Enable,
    Disable,
}

/// State we carry forward across directives.
struct BuildState {
    /// Inherited from the FROM image, mutated by directives along the way.
    image_config: ImageConfig,
    /// FROM layer chain (bottom of the final image).
    base_layers: Vec<LayerSource>,
    /// Layers we've produced (one per RUN / ADD step), in build order.
    new_layers: Vec<LayerSource>,
    /// Drop guards for the on-disk upper-dirs corresponding to
    /// `new_layers`. Kept alive so subsequent overlays can stack them
    /// as lowers, and so layer packaging can re-read them.
    upper_guards: Vec<PersistedUpper>,
    /// Default shell argv for shell-form `RUN`. Updated by `SHELL`.
    current_shell: Vec<String>,
    /// Init system the stage's `ENTRYPOINT` selects, if any. Used to
    /// resolve queued `ENABLE`/`DISABLE` actions at end-of-stage.
    init_system: Option<InitSystem>,
    /// Pending unit symlink ops, materialised as a final synthesised
    /// layer once the init system is known. Empty for stages without
    /// `ENABLE`/`DISABLE`.
    pending_units: Vec<UnitAction>,
}

impl BuildState {
    fn new(base: BaseImage) -> Self {
        let mut image_config = base.config;
        // Ensure umf_type is Container — the engine path is container-only.
        image_config.umf_type = L0Kind::Container;
        // History gets a fresh "umf-engine" leading entry below as
        // RUN/ADD/metadata operations execute, so callers can audit
        // which builder produced which layer.
        Self {
            image_config,
            base_layers: base.layers,
            new_layers: Vec::new(),
            upper_guards: Vec::new(),
            current_shell: vec!["/bin/sh".to_string(), "-c".to_string()],
            init_system: None,
            pending_units: Vec::new(),
        }
    }

    /// Compute the list of lower directories for the next overlay.
    /// Top → bottom; previous uppers (newest first), then the bundle's
    /// own rootfs at the bottom.
    fn lower_stack<'a>(&'a self, bundle_rootfs: &'a Path) -> Vec<&'a Path> {
        let mut lowers: Vec<&Path> = self.upper_guards.iter().rev().map(|u| u.path()).collect();
        lowers.push(bundle_rootfs);
        lowers
    }

    /// Final image-config after all directives have been applied. Pure
    /// data extraction — no mutation.
    fn finalise_image_config(&self) -> ImageConfig {
        self.image_config.clone()
    }

    /// Assemble the full layer chain we'll write into the final image:
    /// base layers first, then our new layers in build order.
    fn assemble_layer_chain(&self) -> Result<Vec<LayerSource>, EngineBuildError> {
        let mut out = Vec::with_capacity(self.base_layers.len() + self.new_layers.len());
        for layer in &self.base_layers {
            out.push(layer.clone());
        }
        for layer in &self.new_layers {
            out.push(layer.clone());
        }
        Ok(out)
    }

    /// Append a freshly-produced layer (from an upper-dir we own a
    /// drop guard for) plus a `history` entry for image-config audit.
    /// Returns a borrow of the pushed layer so the caller can populate
    /// the cache entry.
    fn push_new_layer(
        &mut self,
        upper: PersistedUpper,
        history_line: String,
    ) -> Result<&LayerSource, EngineBuildError> {
        let source = LayerSource::from_directory(upper.path())?;
        debug!(
            diff_id = %source.diff_id,
            blob = %sha256_digest(&source.data),
            "engine build: packaged new layer",
        );
        self.new_layers.push(source);
        self.upper_guards.push(upper);
        self.image_config.history.push(HistoryEntry {
            created: Some(now_rfc3339()),
            created_by: Some(history_line),
            author: Some("umf-engine".to_string()),
            comment: None,
            empty_layer: false,
        });
        // SAFETY: we just pushed `source` above; `last()` is `Some(&source)`.
        // Clippy doesn't track this; the `ok_or_else` is unreachable in
        // practice.
        self.new_layers.last().ok_or_else(|| {
            EngineError::runtime("BUG: just-pushed layer disappeared from BuildState", None).into()
        })
    }

    /// Reuse a cached layer: take ownership of the LayerSource we
    /// already produced on a previous build, plus its history entry.
    /// Adds it to `new_layers` and records the history without
    /// populating `upper_guards` — no upper-dir exists for a cache
    /// hit, and subsequent overlays don't need it as a lower because
    /// the lower-layer data is already present in the cumulative
    /// layout layer chain.
    ///
    /// (Strictly speaking, dropping `upper_guards` means subsequent
    /// RUN steps within the same build won't see this layer's
    /// contents in their overlay's lower stack — they will however
    /// see the *base* image's contents. For the rebuild-with-cache
    /// scenario this is fine: a no-change rebuild has all subsequent
    /// steps cache-hit too, so they never look at the overlay. The
    /// PARTIAL cache miss case is a known limitation tracked as a
    /// follow-up; the cache invalidates conservatively in any case
    /// where parent state shifts.)
    fn adopt_cached_layer(&mut self, layer: LayerSource, history_line: String) {
        self.new_layers.push(layer);
        self.image_config.history.push(HistoryEntry {
            created: Some(now_rfc3339()),
            created_by: Some(history_line),
            author: Some("umf-engine".to_string()),
            comment: None,
            empty_layer: false,
        });
    }

    /// Append an empty-layer history entry (metadata-only step like
    /// `LABEL` or `ENV`). No new layer is produced.
    fn push_metadata_history(&mut self, history_line: String) {
        self.image_config.history.push(HistoryEntry {
            created: Some(now_rfc3339()),
            created_by: Some(history_line),
            author: Some("umf-engine".to_string()),
            comment: None,
            empty_layer: true,
        });
    }
}

// ── Step cache ──────────────────────────────────────────────────────────────
//
// Content-addressable cache for RUN/ADD steps. The key is a SHA-256 over
// the cumulative parent state plus a canonical rendering of the
// directive's inputs; the entry is the digest of the layer blob we
// previously emitted into the layout.
//
// On a no-change rebuild every step hits the cache, so we skip both the
// container execution and the layer-packaging tarball. The acceptance
// criterion for #76 calls this out explicitly.

#[derive(Debug)]
struct StepCache {
    /// `<layout_root>/umf-engine-cache/` — created lazily on first put.
    root: PathBuf,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CachedStep {
    blob_digest: String,
    diff_id: String,
    media_type: String,
    history_line: String,
}

impl StepCache {
    fn for_layout(layout: &ImageLayout) -> Self {
        Self {
            root: layout.root().join("umf-engine-cache"),
        }
    }

    fn lookup(&self, key: &str) -> Option<CachedStep> {
        let path = self.root.join(format!("{key}.json"));
        let bytes = std::fs::read(&path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn store(&self, key: &str, entry: &CachedStep) -> Result<(), EngineBuildError> {
        std::fs::create_dir_all(&self.root)?;
        let bytes = serde_json::to_vec_pretty(entry)?;
        std::fs::write(self.root.join(format!("{key}.json")), bytes)?;
        Ok(())
    }
}

/// Cumulative "parent state" hash — used as the cache key's prefix so
/// a step's cache entry is only valid against the exact layer stack it
/// was produced under.
fn parent_state_hash(state: &BuildState) -> String {
    let mut hasher = Sha256::new();
    for layer in &state.base_layers {
        hasher.update(layer.diff_id.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"--\n");
    for layer in &state.new_layers {
        hasher.update(layer.diff_id.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// Compute a deterministic content digest for a local-path `ADD`
/// source — walks the tree in lexicographic order, hashing each
/// entry's relative path + permissions + content.
fn add_source_digest(src: &Path) -> Result<String, EngineBuildError> {
    let mut hasher = Sha256::new();
    if src.is_file() {
        let bytes = std::fs::read(src)?;
        hasher.update(b"file:");
        hasher.update(
            src.file_name()
                .map_or(b"" as &[u8], |s| s.as_encoded_bytes()),
        );
        hasher.update(b"\n");
        hasher.update(&bytes);
        return Ok(hex::encode(hasher.finalize()));
    }
    // Directory: sorted walk.
    let mut entries: Vec<walkdir::DirEntry> = walkdir::WalkDir::new(src)
        .sort_by_file_name()
        .into_iter()
        .filter_map(Result::ok)
        .collect();
    entries.sort_by(|a, b| a.path().cmp(b.path()));
    for entry in entries {
        let rel = entry
            .path()
            .strip_prefix(src)
            .unwrap_or(entry.path())
            .to_path_buf();
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\n");
        if entry.file_type().is_file() {
            let bytes = std::fs::read(entry.path())?;
            hasher.update(&bytes);
        } else if entry.file_type().is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            hasher.update(b"->");
            hasher.update(target.to_string_lossy().as_bytes());
        }
        hasher.update(b"\n");
    }
    Ok(hex::encode(hasher.finalize()))
}

/// Build a cache key for a RUN step.
///
/// Folds in parent diff-id chain + argv + env + cwd + user +
/// referenced-secret IDs. Secret *content* is never hashed — an
/// unchanged recipe + a rotated secret value still gets a cache hit.
/// Changing which secret a RUN references DOES bust the cache.
fn run_cache_key(
    parent: &str,
    argv: &[String],
    env: &[String],
    cwd: Option<&str>,
    user: Option<&str>,
    secret_ids: &[String],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"RUN\n");
    hasher.update(parent.as_bytes());
    hasher.update(b"\n");
    for a in argv {
        hasher.update(a.as_bytes());
        hasher.update(b"\0");
    }
    hasher.update(b"\nenv:\n");
    for e in env {
        hasher.update(e.as_bytes());
        hasher.update(b"\n");
    }
    hasher.update(b"cwd:");
    hasher.update(cwd.unwrap_or("").as_bytes());
    hasher.update(b"\nuser:");
    hasher.update(user.unwrap_or("").as_bytes());
    hasher.update(b"\nsecrets:\n");
    // Sort so cache key is independent of declaration order.
    let mut ids = secret_ids.to_vec();
    ids.sort();
    for id in &ids {
        hasher.update(id.as_bytes());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

/// Build a cache key for an ADD step.
fn add_cache_key(parent: &str, src_digest: &str, dst: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ADD\n");
    hasher.update(parent.as_bytes());
    hasher.update(b"\n");
    hasher.update(src_digest.as_bytes());
    hasher.update(b"\n");
    hasher.update(dst.as_bytes());
    hex::encode(hasher.finalize())
}

/// Reconstruct a [`LayerSource`] from a [`CachedStep`] entry by reading
/// the blob back from the layout. Returns `Ok(None)` if the blob is
/// missing (cache entry is dead and the step must be re-executed).
fn layer_from_cache(
    layout: &ImageLayout,
    entry: &CachedStep,
) -> Result<Option<LayerSource>, EngineBuildError> {
    if !layout.has_blob(&entry.blob_digest) {
        return Ok(None);
    }
    let bytes = layout.read_blob(&entry.blob_digest)?;
    Ok(Some(LayerSource {
        data: Bytes::from(bytes),
        media_type: entry.media_type.clone(),
        diff_id: entry.diff_id.clone(),
    }))
}

// ── Per-directive dispatch ──────────────────────────────────────────────────

/// Map a [`Directive`] to the coarse [`umf_engine::StepKind`] the
/// engine's hook surface speaks. Used by [`build_one_stage`] to
/// populate the `StepInfo` before each `apply_directive`.
fn classify_directive(d: &Directive) -> umf_engine::StepKind {
    use umf_engine::StepKind;
    match d {
        Directive::Run(_) => StepKind::Run,
        Directive::Add(_) => StepKind::Add,
        _ => StepKind::Metadata,
    }
}

/// One-line summary of a directive, suitable for the `umf debug
/// build` REPL prompt ("Step 3/7: RUN apt-get install nginx"). Kept
/// short — we truncate long RUN commands so a 200-character one-liner
/// doesn't blow out the prompt.
fn describe_directive(d: &Directive) -> String {
    use umf_core::ast::RunCommand;
    let raw = match d {
        Directive::Run(r) => {
            let cmd_text = match &r.command {
                RunCommand::Shell(s) => s.value.clone(),
                RunCommand::Exec(parts) => parts
                    .iter()
                    .map(|p| p.value.clone())
                    .collect::<Vec<_>>()
                    .join(" "),
            };
            format!("RUN {cmd_text}")
        }
        Directive::Add(a) => {
            let src = a.source.as_str();
            format!("ADD {src} {dst}", dst = a.destination.value.as_str())
        }
        Directive::Label(_) => "LABEL".to_string(),
        Directive::Env(_) => "ENV".to_string(),
        Directive::Arg(_) => "ARG".to_string(),
        Directive::User(_) => "USER".to_string(),
        Directive::Workdir(_) => "WORKDIR".to_string(),
        Directive::Entrypoint(_) => "ENTRYPOINT".to_string(),
        Directive::Expose(_) => "EXPOSE".to_string(),
        Directive::Enable(_) => "ENABLE".to_string(),
        Directive::Disable(_) => "DISABLE".to_string(),
        Directive::Hostname(_) => "HOSTNAME".to_string(),
        Directive::Locale(_) => "LOCALE".to_string(),
        Directive::Timezone(_) => "TIMEZONE".to_string(),
        Directive::Firmware(_) => "FIRMWARE".to_string(),
        Directive::Bootloader(_) => "BOOTLOADER".to_string(),
        Directive::Rootfs(_) => "ROOTFS".to_string(),
        Directive::Shell(_) => "SHELL".to_string(),
    };
    truncate_for_prompt(&raw, 80)
}

fn truncate_for_prompt(s: &str, max: usize) -> String {
    let oneline = s.replace('\n', " ");
    if oneline.len() <= max {
        oneline
    } else {
        format!("{}…", &oneline[..max.saturating_sub(1)])
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_directive(
    state: &mut BuildState,
    directive: &Directive,
    context_dir: &Path,
    bundle: &mut Bundle,
    runtime: &LibcontainerRuntime,
    step_n: u32,
    layout: &ImageLayout,
    cache: &StepCache,
    produced: &BTreeMap<String, String>,
    secrets: &ResolvedSecrets,
) -> Result<(), EngineBuildError> {
    match directive {
        Directive::Run(run) => {
            apply_run(state, run, bundle, runtime, step_n, layout, cache, secrets)
        }
        Directive::Add(add) => apply_add(state, add, context_dir, layout, cache, produced),
        Directive::Workdir(wd) => {
            apply_workdir(state, wd);
            Ok(())
        }
        Directive::User(u) => {
            apply_user(state, u);
            Ok(())
        }
        Directive::Env(e) => {
            apply_env(state, e);
            Ok(())
        }
        Directive::Arg(_) => {
            // ARG sets a build-time variable; in this revision we don't
            // expand `${VAR}` in RUN commands, so ARG is effectively a
            // no-op beyond appearing in history. Future enhancement:
            // track ARGs and substitute them in shell-form RUN.
            state.push_metadata_history("ARG (no-op in #76)".to_string());
            Ok(())
        }
        Directive::Shell(s) => {
            apply_shell(state, s);
            Ok(())
        }
        Directive::Label(l) => {
            apply_label(state, l);
            Ok(())
        }
        Directive::Entrypoint(ep) => apply_entrypoint(state, &ep.init),
        // Container-target rejections.
        Directive::Firmware(_) => Err(EngineBuildError::BootChainDirective {
            directive: "FIRMWARE",
        }),
        Directive::Bootloader(_) => Err(EngineBuildError::BootChainDirective {
            directive: "BOOTLOADER",
        }),
        Directive::Rootfs(_) => Err(EngineBuildError::BootChainDirective {
            directive: "ROOTFS",
        }),
        // UMF-native semantics — implemented in #78.
        Directive::Expose(e) => {
            apply_expose(state, e);
            Ok(())
        }
        Directive::Enable(e) => {
            apply_enable(state, e);
            Ok(())
        }
        Directive::Disable(d) => {
            apply_disable(state, d);
            Ok(())
        }
        Directive::Hostname(h) => apply_hostname(state, h),
        Directive::Locale(l) => apply_locale(state, l),
        Directive::Timezone(t) => apply_timezone(state, t),
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_run(
    state: &mut BuildState,
    run: &Run,
    bundle: &mut Bundle,
    runtime: &LibcontainerRuntime,
    step_n: u32,
    layout: &ImageLayout,
    cache: &StepCache,
    secrets: &ResolvedSecrets,
) -> Result<(), EngineBuildError> {
    // Build argv: exec form → as-is; shell form → current_shell + command.
    let (argv, history_summary) = match &run.command {
        RunCommand::Shell(spanned) => {
            let cmd = spanned.value.as_str().to_string();
            let mut argv = state.current_shell.clone();
            argv.push(cmd.clone());
            (argv, format!("RUN {cmd}"))
        }
        RunCommand::Exec(parts) => {
            let argv: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
            let summary = format!("RUN {}", argv.join(" "));
            (argv, summary)
        }
    };

    let env = state.image_config.container.env.clone();
    let cwd = state.image_config.container.working_dir.clone();
    let user = state.image_config.container.user.clone();

    // Build secret bind-mounts requested by this RUN's `--mount=type=secret`
    // options. The cache key folds in the secret IDs (so a recipe edit
    // referencing a different secret busts the cache) but NOT the
    // secret bytes — an unchanged recipe with a rotated secret value
    // still gets a cache hit.
    let mut bind_mounts: Vec<umf_engine::runtime::BindMount> = Vec::new();
    let mut referenced_secret_ids: Vec<String> = Vec::new();
    for mount in &run.mounts {
        match &mount.kind {
            umf_core::ast::RunMountKind::Secret { id, target } => {
                let id_str = id.value.as_str().to_string();
                referenced_secret_ids.push(id_str.clone());
                let host_path = secrets
                    .host_path_for(&id_str)
                    .ok_or_else(|| EngineBuildError::MissingSecret(id_str.clone()))?;
                let container_path = match target {
                    Some(t) => PathBuf::from(t.value.as_str()),
                    None => PathBuf::from(format!("/run/secrets/{id_str}")),
                };
                bind_mounts.push(umf_engine::runtime::BindMount {
                    host_path: host_path.to_path_buf(),
                    container_path,
                    read_only: true,
                });
            }
        }
    }

    // Cache lookup. The key folds in cumulative parent state, argv,
    // env, working dir, user, and the IDs of any referenced secrets.
    let parent = parent_state_hash(state);
    let key = run_cache_key(
        &parent,
        &argv,
        &env,
        cwd.as_deref(),
        user.as_deref(),
        &referenced_secret_ids,
    );
    if let Some(entry) = cache.lookup(&key)
        && let Some(reused) = layer_from_cache(layout, &entry)?
    {
        info!(
            step = step_n,
            "engine build: RUN cache hit (skipping execution)"
        );
        state.adopt_cached_layer(reused, entry.history_line);
        return Ok(());
    }

    // Set up the overlay (stacked lowers = previous uppers + base rootfs)
    // and redirect the bundle's spec at the overlay's merged path.
    let bundle_rootfs = bundle.rootfs().to_path_buf();
    let lowers = state.lower_stack(&bundle_rootfs);
    let overlay = Overlay::mount(&lowers)?;
    bundle.set_root_path(overlay.merged())?;

    // Apply image-config-derived runtime context (env, workdir, user)
    // onto the RunSpec so the RUN step sees what the in-progress image
    // declares.
    let spec = RunSpec {
        id: format!("umf-build-step-{step_n}"),
        argv,
        env,
        working_dir: cwd,
        user,
        bind_mounts,
    };

    let outcome = runtime.run(bundle, &spec)?;
    if !outcome.is_success() {
        return Err(EngineBuildError::RunFailed {
            code: outcome.exit_code.unwrap_or(-1),
            summary: history_summary,
        });
    }

    let upper = overlay.persist_upper()?;
    let layer = state.push_new_layer(upper, history_summary.clone())?;
    cache.store(
        &key,
        &CachedStep {
            blob_digest: sha256_digest(&layer.data),
            diff_id: layer.diff_id.clone(),
            media_type: layer.media_type.clone(),
            history_line: history_summary,
        },
    )?;
    Ok(())
}

fn apply_add(
    state: &mut BuildState,
    add: &Add,
    context_dir: &Path,
    layout: &ImageLayout,
    cache: &StepCache,
    produced: &BTreeMap<String, String>,
) -> Result<(), EngineBuildError> {
    // Reject URL sources for #76; they land in a follow-up.
    let src_path_str = match &add.source {
        AddSource::Path(spanned) => spanned.value.as_str().to_string(),
        AddSource::Url(_) => return Err(EngineBuildError::AddUrlNotSupported),
    };
    let dst = add.destination.value.as_str().to_string();

    // Dispatch on whether this is a cross-stage `ADD --from=<stage>`
    // or a regular local-context ADD. Cross-stage sources resolve
    // against the producing stage's rootfs (which we materialise from
    // its OCI image in the layout); local sources resolve against
    // `context_dir`.
    if let Some(from) = add.from.as_ref() {
        return apply_add_from_stage(
            state,
            &src_path_str,
            &dst,
            from.value.as_str(),
            layout,
            cache,
            produced,
        );
    }

    let history_line = format!("ADD {src_path_str} {dst}");

    // Resolve source relative to context_dir.
    let src_abs = context_dir.join(&src_path_str);
    if !src_abs.exists() {
        return Err(EngineBuildError::AddSourceNotFound {
            path: src_path_str.clone(),
            context: context_dir.display().to_string(),
        });
    }

    // Cache lookup. Source-content digest folds in every file's bytes
    // and path, so any change busts the cache.
    let src_digest = add_source_digest(&src_abs)?;
    let parent = parent_state_hash(state);
    let key = add_cache_key(&parent, &src_digest, &dst);
    if let Some(entry) = cache.lookup(&key)
        && let Some(reused) = layer_from_cache(layout, &entry)?
    {
        info!("engine build: ADD cache hit (skipping copy)");
        state.adopt_cached_layer(reused, entry.history_line);
        return Ok(());
    }

    // Stage a synthetic upper-dir mirroring overlayfs's output, so the
    // packaging machinery (`LayerSource::from_directory`) can pick it up
    // the same way it picks up a RUN's upper. The directory's lifetime
    // is held by a `PersistedUpper` via the same dance.
    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;

    // Compute the destination *inside* the upper-dir. Recipe
    // destinations follow the trailing-slash rule: trailing `/` ⇒
    // directory; otherwise, if src is a directory, dst is a directory;
    // if src is a file and dst has no trailing slash, dst is the file.
    let dst_inside = compute_add_destination(&dst, &src_abs);
    let dst_in_upper = path_within_upper(&upper_root, &dst_inside);
    if let Some(parent) = dst_in_upper.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if src_abs.is_dir() {
        copy_dir_recursive(&src_abs, &dst_in_upper)?;
    } else {
        std::fs::copy(&src_abs, &dst_in_upper)?;
    }

    // Wrap the synthesised upper-dir in a PersistedUpper-shaped guard so
    // it integrates with the BuildState's other upper guards.
    let persisted = PersistedUpper::from_owned_tempdir(upper_holder, upper_root);
    let layer = state.push_new_layer(persisted, history_line.clone())?;
    cache.store(
        &key,
        &CachedStep {
            blob_digest: sha256_digest(&layer.data),
            diff_id: layer.diff_id.clone(),
            media_type: layer.media_type.clone(),
            history_line,
        },
    )?;
    Ok(())
}

/// Handle `ADD --from=<stage> /src /dst`. Materialise the producing
/// stage's rootfs (from its in-layout OCI image), copy the requested
/// path out of it into a fresh upper-dir, and package as a layer.
///
/// Cache key folds in the producing stage's manifest digest plus the
/// requested source path inside it — so changes to the upstream stage
/// invalidate downstream consumers naturally.
fn apply_add_from_stage(
    state: &mut BuildState,
    src_path_str: &str,
    dst: &str,
    from_stage: &str,
    layout: &ImageLayout,
    cache: &StepCache,
    produced: &BTreeMap<String, String>,
) -> Result<(), EngineBuildError> {
    let history_line = format!("ADD --from={from_stage} {src_path_str} {dst}");

    let producer_ref =
        produced
            .get(from_stage)
            .ok_or_else(|| EngineBuildError::AddFromUnknownStage {
                stage: from_stage.to_string(),
            })?;

    let producer_manifest_digest = layout
        .lookup_ref(producer_ref)?
        .ok_or_else(|| RegistryError::NotFound(producer_ref.clone()))?
        .digest;

    // Cache lookup keyed on the producer's manifest digest plus the
    // src path inside it. A no-change rebuild reuses the existing
    // layer blob.
    let parent = parent_state_hash(state);
    let key = cross_stage_add_cache_key(&parent, &producer_manifest_digest, src_path_str, dst);
    if let Some(entry) = cache.lookup(&key)
        && let Some(reused) = layer_from_cache(layout, &entry)?
    {
        info!("engine build: ADD --from cache hit (skipping copy)");
        state.adopt_cached_layer(reused, entry.history_line);
        return Ok(());
    }

    // Materialise the producer's rootfs in a tempdir so we can copy
    // the requested path out of it. Bundle::from_image handles the
    // OCI layer unpacking (with whiteouts). The Bundle's TempDir
    // cleans up when we drop it at end of scope.
    let bundle_opts = BundleOptions {
        hostname: "umf-build-xref".to_string(),
        rootless: false,
        host_uid: 0,
        host_gid: 0,
    };
    let producer_bundle = Bundle::from_image(layout, producer_ref, &bundle_opts)?;

    // The producer's rootfs is at `producer_bundle.rootfs()`. Resolve
    // `src_path_str` relative to it.
    let src_rel = src_path_str.trim_start_matches('/');
    let src_abs = producer_bundle.rootfs().join(src_rel);
    if !src_abs.exists() {
        return Err(EngineBuildError::AddSourceNotFound {
            path: src_path_str.to_string(),
            context: format!("stage `{from_stage}` rootfs"),
        });
    }

    // Build the consumer's upper-dir.
    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;
    let dst_inside = compute_add_destination(dst, &src_abs);
    let dst_in_upper = path_within_upper(&upper_root, &dst_inside);
    if let Some(parent) = dst_in_upper.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if src_abs.is_dir() {
        copy_dir_recursive(&src_abs, &dst_in_upper)?;
    } else {
        std::fs::copy(&src_abs, &dst_in_upper)?;
    }

    let persisted = PersistedUpper::from_owned_tempdir(upper_holder, upper_root);
    let layer = state.push_new_layer(persisted, history_line.clone())?;
    cache.store(
        &key,
        &CachedStep {
            blob_digest: sha256_digest(&layer.data),
            diff_id: layer.diff_id.clone(),
            media_type: layer.media_type.clone(),
            history_line,
        },
    )?;
    Ok(())
}

/// Cache key for `ADD --from=<stage>`. Uses the producer's manifest
/// digest so any change upstream busts the cache.
fn cross_stage_add_cache_key(
    parent: &str,
    producer_manifest_digest: &str,
    src_path: &str,
    dst: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"ADD-FROM\n");
    hasher.update(parent.as_bytes());
    hasher.update(b"\n");
    hasher.update(producer_manifest_digest.as_bytes());
    hasher.update(b"\n");
    hasher.update(src_path.as_bytes());
    hasher.update(b"\n");
    hasher.update(dst.as_bytes());
    hex::encode(hasher.finalize())
}

fn apply_workdir(state: &mut BuildState, wd: &Workdir) {
    let path = wd.path.value.as_str().to_string();
    state.push_metadata_history(format!("WORKDIR {path}"));
    state.image_config.container.working_dir = Some(path);
}

fn apply_user(state: &mut BuildState, u: &User) {
    let name = u.name.value.as_str().to_string();
    state.push_metadata_history(format!("USER {name}"));
    state.image_config.container.user = Some(name);
}

fn apply_env(state: &mut BuildState, e: &Env) {
    let key = e.key.value.as_str().to_string();
    let value = e.value.value.as_str().to_string();
    let entry = format!("{key}={value}");
    // Replace any existing `KEY=...` entry rather than appending a
    // duplicate — later ENV wins on the same key.
    let prefix = format!("{key}=");
    state
        .image_config
        .container
        .env
        .retain(|e| !e.starts_with(&prefix));
    state.image_config.container.env.push(entry.clone());
    state.push_metadata_history(format!("ENV {entry}"));
}

fn apply_shell(state: &mut BuildState, s: &Shell) {
    let argv = match s.kind {
        ShellKind::Sh => vec!["/bin/sh".to_string(), "-c".to_string()],
        ShellKind::Bash => vec!["/bin/bash".to_string(), "-c".to_string()],
        ShellKind::Powershell => vec!["powershell".to_string(), "-command".to_string()],
        ShellKind::None => Vec::new(),
    };
    state.push_metadata_history(format!(
        "SHELL {}",
        if argv.is_empty() {
            "(none)"
        } else {
            "switched"
        }
    ));
    state.current_shell = argv;
}

fn apply_label(state: &mut BuildState, l: &Label) {
    let key = l.key.value.as_str().to_string();
    let value = l.value.value.as_str().to_string();
    state.push_metadata_history(format!("LABEL {key}={value}"));
    state.image_config.container.labels.insert(key, value);
}

fn apply_entrypoint(state: &mut BuildState, init: &EntrypointInit) -> Result<(), EngineBuildError> {
    match init {
        EntrypointInit::Path(spanned) => {
            // Shell-form ENTRYPOINT slurps argv into a single command;
            // we run it via the current shell at image runtime.
            let cmd = spanned.value.clone();
            let mut argv = state.current_shell.clone();
            if argv.is_empty() {
                argv.push("/bin/sh".to_string());
                argv.push("-c".to_string());
            }
            argv.push(cmd.clone());
            state.image_config.container.entrypoint = Some(argv);
            state.init_system = None;
            state.push_metadata_history(format!("ENTRYPOINT {cmd}"));
            Ok(())
        }
        EntrypointInit::Exec(parts) => {
            let argv: Vec<String> = parts.iter().map(|p| p.value.clone()).collect();
            state.push_metadata_history(format!("ENTRYPOINT {}", argv.join(" ")));
            state.image_config.container.entrypoint = Some(argv);
            state.init_system = None;
            Ok(())
        }
        EntrypointInit::None => {
            state.push_metadata_history("ENTRYPOINT none".to_string());
            state.image_config.container.entrypoint = None;
            state.init_system = None;
            Ok(())
        }
        EntrypointInit::Systemd => {
            // systemd as PID 1: canonical invocation is `/usr/sbin/init`
            // on modern distros (and `/sbin/init` for legacy paths via
            // symlinks). Engine path sets the entrypoint accordingly so
            // the resulting image runs systemd when launched.
            state.image_config.container.entrypoint = Some(vec!["/usr/sbin/init".to_string()]);
            state.init_system = Some(InitSystem::Systemd);
            state.push_metadata_history("ENTRYPOINT systemd".to_string());
            Ok(())
        }
        EntrypointInit::OpenRc => {
            state.image_config.container.entrypoint = Some(vec!["/sbin/openrc-init".to_string()]);
            state.init_system = Some(InitSystem::OpenRc);
            state.push_metadata_history("ENTRYPOINT openrc".to_string());
            Ok(())
        }
    }
}

// ── UMF-native semantics ────────────────────────────────────────────────────

/// EXPOSE → image-config metadata. UMF's spec calls for default-deny
/// nftables emission, but on the container target we follow the user's
/// directive in spirit while staying within OCI image-config: the
/// `exposed_ports` field is what container runtimes (podman, containerd)
/// surface to operators.
///
/// nftables emission lives in the VM/bootc/unikernel pipelines (where
/// there's a host network stack to firewall), not in the container
/// target's image-config.
fn apply_expose(state: &mut BuildState, e: &Expose) {
    let proto = match e.protocol {
        ExposeProtocol::Tcp => "tcp",
        ExposeProtocol::Udp => "udp",
    };
    let entry = format!("{}/{proto}", e.port);
    if !state.image_config.container.exposed_ports.contains(&entry) {
        state
            .image_config
            .container
            .exposed_ports
            .push(entry.clone());
    }
    state.push_metadata_history(format!("EXPOSE {entry}"));
}

/// ENABLE → queue a unit-symlink action; materialise at end-of-stage
/// once the init system is known.
fn apply_enable(state: &mut BuildState, e: &Enable) {
    let unit = e.service.value.as_str().to_string();
    state.push_metadata_history(format!("ENABLE {unit}"));
    state.pending_units.push(UnitAction {
        op: UnitOp::Enable,
        unit,
    });
}

/// DISABLE → queue a mask/whiteout action.
fn apply_disable(state: &mut BuildState, d: &Disable) {
    let unit = d.service.value.as_str().to_string();
    state.push_metadata_history(format!("DISABLE {unit}"));
    state.pending_units.push(UnitAction {
        op: UnitOp::Disable,
        unit,
    });
}

/// HOSTNAME → synthesise an `etc/hostname` layer via
/// [`crate::runtime_writer::write_hostname`].
fn apply_hostname(state: &mut BuildState, h: &Hostname) -> Result<(), EngineBuildError> {
    let value = h.hostname.value.as_str().to_string();
    let history_line = format!("HOSTNAME {value}");
    let upper = stage_upper_via(|root| crate::runtime_writer::write_hostname(root, &value))?;
    state.push_new_layer(upper, history_line)?;
    Ok(())
}

/// LOCALE → synthesise an `etc/locale.conf` layer (systemd convention)
/// via [`crate::runtime_writer::write_locale`].
fn apply_locale(state: &mut BuildState, l: &Locale) -> Result<(), EngineBuildError> {
    let value = l.locale.value.as_str().to_string();
    let history_line = format!("LOCALE {value}");
    let upper = stage_upper_via(|root| crate::runtime_writer::write_locale(root, &value))?;
    state.push_new_layer(upper, history_line)?;
    Ok(())
}

/// TIMEZONE → synthesise `etc/localtime` (relative symlink → zoneinfo)
/// plus `etc/timezone` (plain text) in a single layer via
/// [`crate::runtime_writer::write_timezone`].
fn apply_timezone(state: &mut BuildState, t: &Timezone) -> Result<(), EngineBuildError> {
    let zone = t.timezone.value.as_str().to_string();
    let history_line = format!("TIMEZONE {zone}");
    let upper = stage_upper_via(|root| crate::runtime_writer::write_timezone(root, &zone))?;
    state.push_new_layer(upper, history_line)?;
    Ok(())
}

/// Materialise queued `ENABLE`/`DISABLE` actions into a final synthesised
/// layer. Called after all directives have been processed for the stage —
/// once we know the stage's init system.
fn materialise_pending_units(state: &mut BuildState) -> Result<(), EngineBuildError> {
    if state.pending_units.is_empty() {
        return Ok(());
    }

    let Some(init) = state.init_system else {
        // SAFETY: we returned early above when `pending_units` is empty,
        // so `first()` is `Some` here. Clippy doesn't track that
        // invariant; surface a synthesised error rather than `expect`.
        let action = state.pending_units.first().ok_or_else(|| {
            EngineError::runtime("BUG: pending_units empty after non-empty check", None)
        })?;
        return Err(EngineBuildError::EnableWithoutInit {
            directive: match action.op {
                UnitOp::Enable => "ENABLE",
                UnitOp::Disable => "DISABLE",
            },
            unit: action.unit.clone(),
        });
    };

    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;

    let actions = std::mem::take(&mut state.pending_units);
    let mut history_lines: Vec<String> = Vec::new();
    for action in &actions {
        match init {
            InitSystem::Systemd => materialise_systemd_unit(&upper_root, action)?,
            InitSystem::OpenRc => materialise_openrc_unit(&upper_root, action)?,
        }
        let verb = match action.op {
            UnitOp::Enable => "ENABLE",
            UnitOp::Disable => "DISABLE",
        };
        history_lines.push(format!("{verb} {}", action.unit));
    }
    let history_line = history_lines.join("; ");
    let persisted = PersistedUpper::from_owned_tempdir(upper_holder, upper_root);
    state.push_new_layer(persisted, history_line)?;
    Ok(())
}

/// systemd convention:
/// - ENABLE: `/etc/systemd/system/multi-user.target.wants/<unit>` → `/usr/lib/systemd/system/<unit>`.
/// - DISABLE: `/etc/systemd/system/<unit>` → `/dev/null` (masked).
fn materialise_systemd_unit(
    upper_root: &Path,
    action: &UnitAction,
) -> Result<(), EngineBuildError> {
    match action.op {
        UnitOp::Enable => crate::runtime_writer::write_enable_link(
            upper_root,
            crate::runtime_writer::InitSystem::Systemd,
            &action.unit,
        )?,
        UnitOp::Disable => crate::runtime_writer::write_systemd_mask(upper_root, &action.unit)?,
    }
    Ok(())
}

/// OpenRC convention:
/// - ENABLE: standard runlevel symlink via [`crate::runtime_writer`].
/// - DISABLE: OCI whiteout marker (`.wh.<unit>`) under
///   `/etc/runlevels/default/`. The container target writes a whiteout
///   so the runtime overlay reads it as a deletion of the lower-layer
///   entry. (The VM target's `runtime_config.rs` removes physically
///   instead, since staging IS the rootfs being built.)
fn materialise_openrc_unit(upper_root: &Path, action: &UnitAction) -> Result<(), EngineBuildError> {
    match action.op {
        UnitOp::Enable => crate::runtime_writer::write_enable_link(
            upper_root,
            crate::runtime_writer::InitSystem::OpenRc,
            &action.unit,
        )?,
        UnitOp::Disable => crate::runtime_writer::write_oci_whiteout(
            upper_root,
            &format!("etc/runlevels/default/{}", action.unit),
        )?,
    }
    Ok(())
}

/// Helper: build a tempdir, invoke `apply` against its `upper/`
/// subdirectory, and wrap the result as a `PersistedUpper` for
/// packaging into a layer. Used by `apply_hostname` / `apply_locale` /
/// `apply_timezone` to share the staging boilerplate.
fn stage_upper_via<F>(apply: F) -> Result<PersistedUpper, EngineBuildError>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;
    apply(&upper_root)?;
    Ok(PersistedUpper::from_owned_tempdir(upper_holder, upper_root))
}

// ── Image / layer plumbing ──────────────────────────────────────────────────

/// Pull `ref_name` into `layout` and return the canonical (registry-qualified,
/// repository-canonicalized) form under which the pull was recorded —
/// callers should use *that* form when looking the ref up in the layout
/// (which is what the registry client stored).
///
/// Skips the network round-trip if the layout already contains the ref —
/// callers building the same recipe twice (or building a recipe whose
/// FROM is also in their local layout from a separate build) don't pay
/// the registry round-trip on every invocation. The FROM image is
/// content-addressed by digest; refreshing a moving tag is the caller's
/// responsibility (pull explicitly with the registry client).
async fn pull_into_layout(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<String, EngineBuildError> {
    let reference: Reference = ref_name.parse().map_err(|e: oci_client::ParseError| {
        EngineBuildError::InvalidReference(ref_name.to_string(), e.to_string())
    })?;
    let canonical = reference.whole();
    if layout.lookup_ref(&canonical)?.is_some() {
        debug!(ref_name = %canonical, "FROM image already in layout; skipping pull");
        return Ok(canonical);
    }
    let client = RegistryClient::new();
    // Pick up creds from env / `~/.docker/config.json` (the de-facto
    // OCI registry auth file). Falls back to anonymous when nothing
    // is configured.
    let auth = resolve_auth_for(Some(reference.registry()), &CredentialOverride::default());
    let _ = client.pull(&reference, &auth, layout).await?;
    Ok(canonical)
}

fn resolve_base_image(layout: &ImageLayout, ref_name: &str) -> Result<BaseImage, EngineBuildError> {
    use oci_client::manifest::OciManifest;
    use oci_spec::image::{Arch, Os};

    let entry = layout
        .lookup_ref(ref_name)?
        .ok_or_else(|| RegistryError::NotFound(ref_name.to_string()))?;
    let manifest_bytes = layout.read_blob(&entry.digest)?;
    let manifest: OciImageManifest = match serde_json::from_slice::<OciManifest>(&manifest_bytes)? {
        OciManifest::Image(image) => image,
        OciManifest::ImageIndex(index) => {
            let chosen = index
                .manifests
                .iter()
                .find(|m| {
                    m.platform.as_ref().is_some_and(|p| {
                        p.os == Os::Linux
                            && p.architecture == Arch::Amd64
                            && p.variant.as_deref().is_none_or(|v| v.is_empty())
                    })
                })
                .or_else(|| {
                    index.manifests.iter().find(|m| {
                        m.platform
                            .as_ref()
                            .is_some_and(|p| p.os == Os::Linux && p.architecture == Arch::Amd64)
                    })
                })
                .or_else(|| index.manifests.first())
                .ok_or_else(|| EngineError::runtime("image index has no manifests", None))?;
            let child_bytes = layout.read_blob(&chosen.digest)?;
            serde_json::from_slice(&child_bytes)?
        }
    };

    let config_bytes = layout.read_blob(&manifest.config.digest)?;
    let raw_config: serde_json::Value = serde_json::from_slice(&config_bytes)?;
    let image_config = image_config_from_raw(&raw_config);

    let diff_ids = extract_diff_ids(&raw_config);
    if diff_ids.len() != manifest.layers.len() {
        return Err(EngineBuildError::BaseImageLayerCountMismatch {
            layers: manifest.layers.len(),
            diff_ids: diff_ids.len(),
        });
    }

    let mut layers = Vec::with_capacity(manifest.layers.len());
    for (descriptor, diff_id) in manifest.layers.iter().zip(diff_ids.iter()) {
        let blob = layout.read_blob(&descriptor.digest)?;
        layers.push(LayerSource {
            data: Bytes::from(blob),
            media_type: descriptor.media_type.clone(),
            diff_id: diff_id.clone(),
        });
    }

    Ok(BaseImage {
        layers,
        config: image_config,
    })
}

/// Translate a raw image-config JSON into our [`ImageConfig`].
fn image_config_from_raw(raw: &serde_json::Value) -> ImageConfig {
    let architecture = raw
        .get("architecture")
        .and_then(|v| v.as_str())
        .unwrap_or("amd64")
        .to_string();
    let os = raw
        .get("os")
        .and_then(|v| v.as_str())
        .unwrap_or("linux")
        .to_string();

    let mut container = ContainerConfig::default();
    if let Some(cfg) = raw.get("config") {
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
            let mut out: BTreeMap<String, String> = BTreeMap::new();
            for (k, v) in labels {
                if let Some(s) = v.as_str() {
                    out.insert(k.clone(), s.to_string());
                }
            }
            container.labels = out;
        }
    }

    ImageConfig {
        architecture,
        os,
        created: None,
        author: None,
        container,
        history: Vec::new(),
        umf_type: L0Kind::Container,
        umf_spec: None,
    }
}

fn extract_diff_ids(raw: &serde_json::Value) -> Vec<String> {
    raw.get("rootfs")
        .and_then(|r| r.get("diff_ids"))
        .and_then(|d| d.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ── ADD helpers ─────────────────────────────────────────────────────────────

fn compute_add_destination(dst: &str, src: &Path) -> String {
    // Trailing-slash + source-shape rules:
    //  - If `dst` ends with `/`, dst is always a directory; src lands inside.
    //  - If src is a directory, dst is a directory; recurse.
    //  - Otherwise dst is the destination filename.
    if dst.ends_with('/') {
        let leaf = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_string());
        format!("{dst}{leaf}")
    } else if src.is_dir() {
        format!("{dst}/")
    } else {
        dst.to_string()
    }
}

/// Resolve `dst_inside` (a path string, possibly leading-/, possibly
/// relative) against `upper_root`. Strips a leading `/` so absolute
/// recipe paths land relative to the upper-dir (which represents the
/// rootfs).
fn path_within_upper(upper_root: &Path, dst_inside: &str) -> PathBuf {
    let trimmed = dst_inside.trim_start_matches('/');
    upper_root.join(trimmed)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let child_src = entry.path();
        let child_dst = dst.join(entry.file_name());
        if kind.is_dir() {
            copy_dir_recursive(&child_src, &child_dst)?;
        } else if kind.is_symlink() {
            let target = std::fs::read_link(&child_src)?;
            std::os::unix::fs::symlink(&target, &child_dst)?;
        } else {
            std::fs::copy(&child_src, &child_dst)?;
        }
    }
    Ok(())
}

// ── Misc ────────────────────────────────────────────────────────────────────

/// Render the current wall-clock time as an RFC 3339 string for the
/// image-config `history[*].created` field.
///
/// Honours `SOURCE_DATE_EPOCH` (Reproducible Builds convention) so
/// downstream tests can pin the timestamp.
fn now_rfc3339() -> String {
    let epoch_secs = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse::<i64>().ok())
        .or_else(|| {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .ok()
                .map(|d| d.as_secs() as i64)
        })
        .unwrap_or(0);
    // Convert epoch → civil time without pulling in chrono. Same shape
    // as the existing `civil_from_epoch` helper in stage.rs; copied
    // here to avoid pulling a builder-module cross-dep that would
    // bloat the engine_build entry point.
    let (year, month, day, hh, mm, ss) = civil_from_epoch(epoch_secs);
    format!("{year:04}-{month:02}-{day:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Days-from-epoch → (year, month, day, hh, mm, ss). Howard Hinnant's
/// `civil_from_days` algorithm — accurate across the full proleptic
/// Gregorian calendar.
const fn civil_from_epoch(epoch_secs: i64) -> (i32, u32, u32, u32, u32, u32) {
    let secs_per_day = 86_400_i64;
    let days = epoch_secs.div_euclid(secs_per_day);
    let day_secs = epoch_secs.rem_euclid(secs_per_day);
    let hh = (day_secs / 3600) as u32;
    let mm = ((day_secs % 3600) / 60) as u32;
    let ss = (day_secs % 60) as u32;

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5) + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y as i32, m as u32, d as u32, hh, mm, ss)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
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

    #[test]
    fn add_destination_with_trailing_slash_appends_basename() {
        let src = std::path::PathBuf::from("/tmp/nginx.conf");
        assert_eq!(
            compute_add_destination("/etc/nginx/", &src),
            "/etc/nginx/nginx.conf"
        );
    }

    #[test]
    fn add_destination_to_file_keeps_destination_verbatim() {
        let src = std::path::PathBuf::from("/tmp/source.txt");
        assert_eq!(
            compute_add_destination("/etc/target.txt", &src),
            "/etc/target.txt"
        );
    }

    #[test]
    fn add_destination_for_directory_source_forces_directory_form() {
        let dir = TempDir::new().unwrap();
        // make src a directory
        let dst = compute_add_destination("/opt/foo", dir.path());
        assert_eq!(dst, "/opt/foo/");
    }

    #[test]
    fn path_within_upper_strips_leading_slash() {
        let upper = std::path::Path::new("/tmp/staging/upper");
        assert_eq!(
            path_within_upper(upper, "/etc/foo"),
            std::path::PathBuf::from("/tmp/staging/upper/etc/foo"),
        );
        assert_eq!(
            path_within_upper(upper, "etc/foo"),
            std::path::PathBuf::from("/tmp/staging/upper/etc/foo"),
        );
    }

    #[test]
    fn add_source_digest_changes_when_file_contents_change() {
        let dir = TempDir::new().unwrap();
        let f = dir.path().join("a.txt");
        std::fs::write(&f, b"one").unwrap();
        let d1 = add_source_digest(&f).unwrap();
        std::fs::write(&f, b"two").unwrap();
        let d2 = add_source_digest(&f).unwrap();
        assert_ne!(d1, d2);
    }

    #[test]
    fn run_cache_key_is_stable_for_equal_inputs() {
        let a = run_cache_key(
            "parent-state",
            &["/bin/sh".into(), "-c".into(), "echo hi".into()],
            &["PATH=/usr/bin".into()],
            Some("/"),
            None,
            &[],
        );
        let b = run_cache_key(
            "parent-state",
            &["/bin/sh".into(), "-c".into(), "echo hi".into()],
            &["PATH=/usr/bin".into()],
            Some("/"),
            None,
            &[],
        );
        assert_eq!(a, b);
    }

    #[test]
    fn run_cache_key_changes_when_argv_changes() {
        let a = run_cache_key(
            "parent",
            &["echo".into(), "hi".into()],
            &[],
            None,
            None,
            &[],
        );
        let b = run_cache_key(
            "parent",
            &["echo".into(), "bye".into()],
            &[],
            None,
            None,
            &[],
        );
        assert_ne!(a, b);
    }

    #[test]
    fn run_cache_key_changes_when_referenced_secrets_change() {
        let none = run_cache_key("parent", &["sh".into()], &[], None, None, &[]);
        let one = run_cache_key(
            "parent",
            &["sh".into()],
            &[],
            None,
            None,
            &["signing-key".into()],
        );
        let two = run_cache_key(
            "parent",
            &["sh".into()],
            &[],
            None,
            None,
            &["signing-key".into(), "registry-token".into()],
        );
        assert_ne!(none, one);
        assert_ne!(one, two);
    }

    #[test]
    fn run_cache_key_independent_of_secret_id_order() {
        let a = run_cache_key("p", &[], &[], None, None, &["a".into(), "b".into()]);
        let b = run_cache_key("p", &[], &[], None, None, &["b".into(), "a".into()]);
        assert_eq!(a, b);
    }

    // ── UMF-native semantics — directives that emit synthesised
    //     upper-dirs without invoking libcontainer ─────────────────────

    fn empty_state() -> BuildState {
        let base = BaseImage {
            layers: Vec::new(),
            config: ImageConfig::default(),
        };
        BuildState::new(base)
    }

    fn upper_root_of_last(state: &BuildState) -> &Path {
        state
            .upper_guards
            .last()
            .expect("at least one upper guard")
            .path()
    }

    #[test]
    fn expose_appends_to_image_config_exposed_ports() {
        let mut state = empty_state();
        apply_expose(
            &mut state,
            &Expose {
                port: 80,
                protocol: ExposeProtocol::Tcp,
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        apply_expose(
            &mut state,
            &Expose {
                port: 443,
                protocol: ExposeProtocol::Tcp,
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        // Duplicate suppressed.
        apply_expose(
            &mut state,
            &Expose {
                port: 80,
                protocol: ExposeProtocol::Tcp,
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        assert_eq!(
            state.image_config.container.exposed_ports,
            vec!["80/tcp".to_string(), "443/tcp".to_string()],
        );
    }

    #[test]
    fn hostname_synthesises_etc_hostname_layer() {
        let mut state = empty_state();
        let hostname_value =
            umf_core::types::HostnameValue::new("umf-host".to_string()).expect("valid hostname");
        let h = Hostname {
            hostname: umf_core::ast::Spanned::new(hostname_value, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        };
        apply_hostname(&mut state, &h).expect("apply_hostname");
        let written = std::fs::read_to_string(upper_root_of_last(&state).join("etc/hostname"))
            .expect("read etc/hostname");
        assert_eq!(written, "umf-host\n");
    }

    #[test]
    fn locale_writes_etc_locale_conf_with_lang_line() {
        let mut state = empty_state();
        let locale_value =
            umf_core::types::LocaleValue::new("en_US.UTF-8".to_string()).expect("valid locale");
        let l = Locale {
            locale: umf_core::ast::Spanned::new(locale_value, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        };
        apply_locale(&mut state, &l).expect("apply_locale");
        let body = std::fs::read_to_string(upper_root_of_last(&state).join("etc/locale.conf"))
            .expect("read etc/locale.conf");
        assert_eq!(body, "LANG=en_US.UTF-8\n");
    }

    #[test]
    fn timezone_writes_etc_timezone_and_localtime_symlink() {
        let mut state = empty_state();
        let zone =
            umf_core::types::IanaTimezone::new("Europe/Paris".to_string()).expect("valid zone");
        let t = Timezone {
            timezone: umf_core::ast::Spanned::new(zone, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        };
        apply_timezone(&mut state, &t).expect("apply_timezone");
        let upper = upper_root_of_last(&state);
        // etc/timezone is plain text.
        let zone_text = std::fs::read_to_string(upper.join("etc/timezone")).expect("read tz");
        assert_eq!(zone_text, "Europe/Paris\n");
        // etc/localtime is a symlink to zoneinfo.
        let meta = std::fs::symlink_metadata(upper.join("etc/localtime")).expect("lstat tz");
        assert!(meta.file_type().is_symlink());
        let target = std::fs::read_link(upper.join("etc/localtime")).expect("readlink tz");
        assert_eq!(
            target.to_string_lossy(),
            "../usr/share/zoneinfo/Europe/Paris"
        );
    }

    #[test]
    fn enable_without_init_errors_at_materialisation() {
        let mut state = empty_state();
        let unit = umf_core::types::ServiceUnitName::new("nginx.service".to_string())
            .expect("valid service");
        let e = Enable {
            service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        };
        apply_enable(&mut state, &e);
        // No ENTRYPOINT yet → no init_system → materialisation errors.
        let err = materialise_pending_units(&mut state).unwrap_err();
        match err {
            EngineBuildError::EnableWithoutInit { directive, unit } => {
                assert_eq!(directive, "ENABLE");
                assert_eq!(unit, "nginx.service");
            }
            other => panic!("expected EnableWithoutInit, got {other:?}"),
        }
    }

    #[test]
    fn enable_with_systemd_emits_wants_symlink() {
        let mut state = empty_state();
        state.init_system = Some(InitSystem::Systemd);
        let unit = umf_core::types::ServiceUnitName::new("nginx.service".to_string())
            .expect("valid service");
        apply_enable(
            &mut state,
            &Enable {
                service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        materialise_pending_units(&mut state).expect("materialise");
        let upper = upper_root_of_last(&state);
        let wants = upper.join("etc/systemd/system/multi-user.target.wants/nginx.service");
        let meta = std::fs::symlink_metadata(&wants).expect("lstat wants");
        assert!(meta.file_type().is_symlink());
        let target = std::fs::read_link(&wants).expect("readlink wants");
        assert_eq!(
            target.to_string_lossy(),
            "/usr/lib/systemd/system/nginx.service"
        );
    }

    #[test]
    fn disable_with_systemd_emits_dev_null_mask() {
        let mut state = empty_state();
        state.init_system = Some(InitSystem::Systemd);
        let unit = umf_core::types::ServiceUnitName::new("bad.service".to_string())
            .expect("valid service");
        apply_disable(
            &mut state,
            &Disable {
                service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        materialise_pending_units(&mut state).expect("materialise");
        let upper = upper_root_of_last(&state);
        let masked = upper.join("etc/systemd/system/bad.service");
        let target = std::fs::read_link(&masked).expect("readlink mask");
        assert_eq!(target.to_string_lossy(), "/dev/null");
    }

    #[test]
    fn enable_with_openrc_emits_runlevel_symlink() {
        let mut state = empty_state();
        state.init_system = Some(InitSystem::OpenRc);
        let unit =
            umf_core::types::ServiceUnitName::new("crond".to_string()).expect("valid service");
        apply_enable(
            &mut state,
            &Enable {
                service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        materialise_pending_units(&mut state).expect("materialise");
        let upper = upper_root_of_last(&state);
        let target =
            std::fs::read_link(upper.join("etc/runlevels/default/crond")).expect("readlink crond");
        assert_eq!(target.to_string_lossy(), "/etc/init.d/crond");
    }

    #[test]
    fn disable_with_openrc_writes_whiteout() {
        let mut state = empty_state();
        state.init_system = Some(InitSystem::OpenRc);
        let unit =
            umf_core::types::ServiceUnitName::new("unwanted".to_string()).expect("valid service");
        apply_disable(
            &mut state,
            &Disable {
                service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
                span: umf_core::ast::Span::new(0, 0),
            },
        );
        materialise_pending_units(&mut state).expect("materialise");
        let upper = upper_root_of_last(&state);
        let whiteout = upper.join("etc/runlevels/default/.wh.unwanted");
        assert!(whiteout.exists(), "whiteout marker missing");
    }
}
