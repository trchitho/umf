//! Per-directive dispatch and the individual `apply_*` handlers.
//!
//! [`apply_directive`] is the single entry point [`super::build_one_stage`]
//! calls per AST directive; it fans out to the RUN / ADD / metadata
//! handlers below. RUN and ADD synthesise layers (via the engine or a
//! staged upper-dir); the metadata directives mutate the in-progress
//! image-config in place.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tempfile::TempDir;
use tracing::info;
use umf_core::ast::{
    Add, AddSource, Directive, Disable, Enable, EntrypointInit, Env, Expose, ExposeProtocol,
    Hostname, Label, Locale, Run, RunCommand, Shell, ShellKind, Timezone, User, Workdir,
};
use umf_engine::backends::LibcontainerRuntime;
use umf_engine::bundle::{Bundle, BundleOptions, LayerStrategy};
use umf_engine::overlay::{Overlay, PersistedUpper};
use umf_engine::runtime::{ContainerRuntime, RunSpec};
use umf_oci::image::{LayerCompression, LayerSource};
use umf_oci::registry::ImageLayout;
use umf_oci::registry::error::RegistryError;
use umf_oci::registry::layout::sha256_digest;

use super::EngineBuildError;
use super::cache::{
    CachedStep, StepCache, add_cache_key, add_source_digest, cross_stage_add_cache_key,
    layer_from_cache, oci_image_add_cache_key, parent_state_hash, run_cache_key, url_add_cache_key,
};
use super::fetch::{FetchedUrl, url_leaf};
use super::secrets::ResolvedSecrets;
use super::state::{BuildState, InitSystem, UnitAction, UnitOp};
use super::units::stage_upper_via;

/// Map a [`Directive`] to the coarse [`umf_engine::StepKind`] the
/// engine's hook surface speaks. Used by [`super::build_one_stage`] to
/// populate the `StepInfo` before each `apply_directive`.
pub(crate) fn classify_directive(d: &Directive) -> umf_engine::StepKind {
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
pub(crate) fn describe_directive(d: &Directive) -> String {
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
        Directive::Shell(_) => "SHELL".to_string(),
    };
    truncate_for_prompt(&raw, 80)
}

fn truncate_for_prompt(s: &str, max: usize) -> String {
    let oneline = s.replace('\n', " ");
    if oneline.chars().count() <= max {
        oneline
    } else {
        // Cut on a char boundary: the old `&oneline[..max-1]` byte-slice
        // panicked when a RUN command had a multi-byte char at the boundary.
        let head: String = oneline.chars().take(max.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

/// Outcome of applying one directive.
pub(crate) enum StepFlow {
    /// Directive applied; proceed to the next step.
    Continue,
    /// A `RUN` missed the cache *after* an earlier step in the stage was
    /// adopted from cache, so the overlay lower stack is missing layers and
    /// executing here would build against an incomplete filesystem. The caller
    /// must discard this attempt and rebuild the stage with cache lookups
    /// disabled so every step re-executes and `upper_guards` is complete.
    RebuildWithoutCache,
}

/// Read-only context threaded through every directive handler in a stage build:
/// the RUN runtime, the OCI layout, the step cache, resolved build secrets, the
/// build-context dir, and the multi-stage `produced` map. Built once per stage
/// in `build_one_stage`, it replaces the six-ref argument clump that used to
/// ride through `apply_directive` / `apply_run` / `apply_add*`.
pub(crate) struct BuildCtx<'a> {
    /// libcontainer runtime that executes RUN steps.
    pub runtime: &'a LibcontainerRuntime,
    /// On-disk OCI layout (base pulls, stage reads, cache sidecars).
    pub layout: &'a ImageLayout,
    /// Per-step content-addressed layer cache.
    pub cache: &'a StepCache,
    /// Materialised build-time secrets, looked up by RUN `--mount`.
    pub secrets: &'a ResolvedSecrets,
    /// Build context directory (source root for `ADD`).
    pub context_dir: &'a Path,
    /// Layer compression codec for this build (from
    /// [`super::EngineBuildOptions::compression`]); stamped onto the
    /// [`BuildState`] so packaging and cache keys agree on it.
    pub compression: LayerCompression,
    /// `ADD <url>` payloads, fetched once in [`super::build`]'s async
    /// phase and staged in tempfiles, keyed by the recipe's URL string.
    pub fetched_urls: &'a BTreeMap<String, FetchedUrl>,
    /// Map of completed stage name → in-layout ref (for `ADD --from`).
    pub produced: &'a BTreeMap<String, String>,
    /// Target CPU architecture (from `--platform`). Folded into the RUN /
    /// ADD cache keys so a layout shared across arches stays isolated.
    pub architecture: umf_core::architecture::Architecture,
}

pub(crate) fn apply_directive(
    ctx: &BuildCtx,
    state: &mut BuildState,
    bundle: &mut Bundle,
    directive: &Directive,
    step_n: u32,
    lookup_cache: bool,
) -> Result<StepFlow, EngineBuildError> {
    match directive {
        Directive::Run(run) => apply_run(ctx, state, bundle, run, step_n, lookup_cache),
        Directive::Add(add) => {
            apply_add(ctx, state, add, lookup_cache).map(|()| StepFlow::Continue)
        }
        Directive::Workdir(wd) => {
            apply_workdir(state, wd);
            Ok(StepFlow::Continue)
        }
        Directive::User(u) => {
            apply_user(state, u);
            Ok(StepFlow::Continue)
        }
        Directive::Env(e) => {
            apply_env(state, e);
            Ok(StepFlow::Continue)
        }
        Directive::Arg(_) => {
            // ARG sets a build-time variable; in this revision we don't
            // expand `${VAR}` in RUN commands, so ARG is effectively a
            // no-op beyond appearing in history. Future enhancement:
            // track ARGs and substitute them in shell-form RUN.
            state.push_metadata_history("ARG (no-op)".to_string());
            Ok(StepFlow::Continue)
        }
        Directive::Shell(s) => {
            apply_shell(state, s);
            Ok(StepFlow::Continue)
        }
        Directive::Label(l) => {
            apply_label(state, l);
            Ok(StepFlow::Continue)
        }
        Directive::Entrypoint(ep) => apply_entrypoint(state, &ep.init).map(|()| StepFlow::Continue),
        Directive::Expose(e) => {
            apply_expose(state, e);
            Ok(StepFlow::Continue)
        }
        Directive::Enable(e) => {
            apply_enable(state, e);
            Ok(StepFlow::Continue)
        }
        Directive::Disable(d) => {
            apply_disable(state, d);
            Ok(StepFlow::Continue)
        }
        Directive::Hostname(h) => apply_hostname(state, h).map(|()| StepFlow::Continue),
        Directive::Locale(l) => apply_locale(state, l).map(|()| StepFlow::Continue),
        Directive::Timezone(t) => apply_timezone(state, t).map(|()| StepFlow::Continue),
    }
}

fn apply_run(
    ctx: &BuildCtx,
    state: &mut BuildState,
    bundle: &mut Bundle,
    run: &Run,
    step_n: u32,
    lookup_cache: bool,
) -> Result<StepFlow, EngineBuildError> {
    let &BuildCtx {
        runtime,
        layout,
        cache,
        secrets,
        architecture,
        ..
    } = ctx;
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
        architecture.oci_arch_string(),
        state.compression.media_type(),
        &parent,
        &argv,
        &env,
        cwd.as_deref(),
        user.as_deref(),
        &referenced_secret_ids,
    );
    if lookup_cache
        && let Some(entry) = cache.lookup(&key)
        && let Some(reused) = layer_from_cache(layout, &entry)?
    {
        info!(
            step = step_n,
            "engine build: RUN cache hit (skipping execution)"
        );
        state.adopt_cached_layer(reused, entry.history_line);
        return Ok(StepFlow::Continue);
    }

    // Cache miss (or lookups disabled for this attempt). If an earlier step in
    // this stage was satisfied from cache, its layer is in `new_layers` but not
    // in `upper_guards`, so the overlay below would be missing it — executing
    // here would build against an incomplete filesystem and silently cache the
    // wrong result. Bail; `build_one_stage` rebuilds the stage without cache
    // lookups so every step re-executes against a correct overlay.
    if state.adopted_from_cache {
        return Ok(StepFlow::RebuildWithoutCache);
    }

    // Set up the overlay (stacked lowers = previous uppers + the base
    // image's lower stack) and redirect the bundle's spec at the
    // overlay's merged path. The base lowers are copied to owned PathBufs
    // so the immutable borrow of `bundle` ends before `set_root_path`
    // needs `&mut bundle`. The merge strategy yields one rootfs dir; the
    // erofs strategy yields one mountpoint per base layer.
    let base_lowers: Vec<std::path::PathBuf> = bundle
        .base_lowers()
        .iter()
        .map(|p| p.to_path_buf())
        .collect();
    let base_refs: Vec<&Path> = base_lowers
        .iter()
        .map(std::path::PathBuf::as_path)
        .collect();
    let lowers = state.lower_stack(&base_refs);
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
    // Store unconditionally (even on a cache-lookups-disabled rebuild) so the
    // cache repopulates and the next identical build is an all-hit fast path.
    store_layer_cache(cache, &key, layer, history_summary)?;
    Ok(StepFlow::Continue)
}

fn apply_add(
    ctx: &BuildCtx,
    state: &mut BuildState,
    add: &Add,
    lookup_cache: bool,
) -> Result<(), EngineBuildError> {
    let &BuildCtx {
        context_dir,
        layout,
        cache,
        architecture,
        ..
    } = ctx;
    let src_path_str = match &add.source {
        AddSource::Path(spanned) => spanned.value.as_str().to_string(),
        AddSource::Url(spanned) => {
            return apply_add_url(
                ctx,
                state,
                spanned.value.as_str(),
                add.destination.value.as_str(),
                lookup_cache,
            );
        }
        AddSource::Oci(spanned) => {
            return apply_add_oci_image(
                ctx,
                state,
                spanned.value.as_str(),
                add.destination.value.as_str(),
                lookup_cache,
            );
        }
    };
    let dst = add.destination.value.as_str().to_string();

    // Containment (#229): every ADD path is resolved relative to a root — the
    // build context, a producing stage's rootfs, or the consumer's upper-dir.
    // A `..` component lets `Path::join` climb out of that root and read host
    // files into a layer or write outside the image, so reject it on both the
    // source and destination before any join. This single check guards both
    // the local and the cross-stage paths below.
    reject_traversal("source", &src_path_str)?;
    reject_traversal("destination", &dst)?;

    // Cross-stage `ADD --from=<stage>` resolves against the producing stage's
    // rootfs (materialised from its OCI image in the layout); a local source
    // resolves against `context_dir`.
    if let Some(from) = add.from.as_ref() {
        return apply_add_from_stage(
            ctx,
            state,
            &src_path_str,
            &dst,
            from.value.as_str(),
            lookup_cache,
        );
    }

    let history_line = format!("ADD {src_path_str} {dst}");

    // Resolve source relative to context_dir. Strip a leading `/` first:
    // `Path::join` with an absolute path discards `context_dir`, so an absolute
    // ADD source would otherwise read straight from the host root (#229). The
    // cross-stage handler strips the same way; `..` is already rejected above.
    let src_abs = context_dir.join(src_path_str.trim_start_matches('/'));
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
    let key = add_cache_key(
        architecture.oci_arch_string(),
        state.compression.media_type(),
        &parent,
        &src_digest,
        &dst,
    );
    if lookup_cache
        && let Some(entry) = cache.lookup(&key)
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
        crate::fsutil::copy_dir_recursive(&src_abs, &dst_in_upper)?;
    } else {
        std::fs::copy(&src_abs, &dst_in_upper)?;
    }

    // Wrap the synthesised upper-dir in a PersistedUpper-shaped guard so
    // it integrates with the BuildState's other upper guards.
    package_and_cache_upper(state, cache, &key, upper_holder, upper_root, history_line)
}

/// Handle `ADD --from=<stage> /src /dst`. Materialise the producing
/// stage's rootfs (from its in-layout OCI image), copy the requested
/// path out of it into a fresh upper-dir, and package as a layer.
///
/// Cache key folds in the producing stage's manifest digest plus the
/// requested source path inside it — so changes to the upstream stage
/// invalidate downstream consumers naturally.
fn apply_add_from_stage(
    ctx: &BuildCtx,
    state: &mut BuildState,
    src_path_str: &str,
    dst: &str,
    from_stage: &str,
    lookup_cache: bool,
) -> Result<(), EngineBuildError> {
    let &BuildCtx {
        layout,
        cache,
        produced,
        architecture,
        ..
    } = ctx;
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
    let key = cross_stage_add_cache_key(
        state.compression.media_type(),
        &parent,
        &producer_manifest_digest,
        src_path_str,
        dst,
    );
    if lookup_cache
        && let Some(entry) = cache.lookup(&key)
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
        // Cross-stage ADD reads files straight out of `rootfs()`, so it
        // needs the merged tree — not the erofs lower stack.
        layer_strategy: LayerStrategy::Merge,
        architecture,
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
        crate::fsutil::copy_dir_recursive(&src_abs, &dst_in_upper)?;
    } else {
        std::fs::copy(&src_abs, &dst_in_upper)?;
    }

    package_and_cache_upper(state, cache, &key, upper_holder, upper_root, history_line)
}

/// Handle `ADD <url> <dst>`: consume the payload fetched up front by
/// [`super::build`]'s async phase, sniff it by magic number (the spec's
/// fingerprinting contract — extensions are never trusted), and either
/// extract it or place it as a file:
///
/// - **tar / tar.gz** — extracted so the *contents* land at `dst` (always
///   a directory), via [`BuildStaging`]'s traversal-contained unpack.
/// - **xz / bzip2 / zstd / zip-like** — a clear "not extracted yet" error
///   rather than a silent file placement of something the recipe author
///   expected to be unpacked.
/// - **anything else** — a plain file at `dst`, with docker's
///   trailing-slash rule (the URL's leaf name lands inside a `dst/`).
///
/// The layer cache keys on the payload's sha256 — computed during the
/// fetch — so an unchanged remote is a cache hit even though it is
/// re-downloaded every build (docker semantics), and a silently-changed
/// remote busts the cache.
fn apply_add_url(
    ctx: &BuildCtx,
    state: &mut BuildState,
    url: &str,
    dst: &str,
    lookup_cache: bool,
) -> Result<(), EngineBuildError> {
    let &BuildCtx {
        layout,
        cache,
        fetched_urls,
        ..
    } = ctx;
    let history_line = format!("ADD {url} {dst}");
    reject_traversal("destination", dst)?;

    let fetched = fetched_urls.get(url).ok_or_else(|| {
        // Unreachable by construction — build() fetches every URL source
        // before walking directives — but a clear error beats a panic.
        EngineBuildError::AddUrlFetchFailed {
            url: url.to_string(),
            detail: "payload was not staged by the fetch phase".to_string(),
        }
    })?;

    let parent = parent_state_hash(state);
    let key = url_add_cache_key(
        state.compression.media_type(),
        &parent,
        &fetched.digest,
        dst,
    );
    if lookup_cache
        && let Some(cached) = cache.lookup(&key)
        && let Some(reused) = layer_from_cache(layout, &cached)?
    {
        info!("engine build: ADD <url> cache hit (skipping unpack)");
        state.adopt_cached_layer(reused, cached.history_line);
        return Ok(());
    }

    // Sniff the payload by magic number, never by extension.
    let payload = std::fs::read(fetched.file.path())?;
    let format = umf_oci::format::detect(&payload);

    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;

    use umf_oci::format::Format;
    match format {
        Format::Tar | Format::Gzip => {
            // Extract through the staging machinery: it decodes gzip or
            // plain tar and contains path traversal, the same guarantees
            // the bootable userland unpack already relies on.
            let mut staging = umf_oci::staging::BuildStaging::new()?;
            staging.unpack_tar_bytes(&payload)?;
            let dst_dir = path_within_upper(&upper_root, dst);
            std::fs::create_dir_all(&dst_dir)?;
            crate::fsutil::copy_dir_recursive(staging.path(), &dst_dir)?;
        }
        Format::Zstd | Format::Xz | Format::Bzip2 | Format::Squashfs => {
            return Err(EngineBuildError::AddUrlArchiveUnsupported {
                url: url.to_string(),
                format: format.as_str().to_string(),
            });
        }
        Format::Unknown => {
            // A plain file. Trailing-slash rule: `/dst/` takes the URL's
            // leaf name; otherwise `dst` names the file itself.
            let dst_inside = if dst.ends_with('/') {
                format!("{dst}{}", url_leaf(url))
            } else {
                dst.to_string()
            };
            reject_traversal("destination", &dst_inside)?;
            let dst_in_upper = path_within_upper(&upper_root, &dst_inside);
            if let Some(parent) = dst_in_upper.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&dst_in_upper, &payload)?;
        }
    }

    package_and_cache_upper(state, cache, &key, upper_holder, upper_root, history_line)
}

/// Handle a bare `ADD <oci-ref> <dst>` on the container target: lay the
/// external image's merged rootfs **contents** at `dst`, packaged as one
/// layer — the same base-userland semantics the bootable target gives the
/// directive, so a recipe means one thing regardless of shape.
///
/// `dst` is always treated as a directory: `ADD imagilux/rootfs:7 /` lays
/// a userland on the root tree; it never nests the source under a leaf
/// directory the way a local directory ADD would. The image itself was
/// pulled into the layout by the stage pre-pass (the directive walk is
/// synchronous); resolution here re-canonicalizes the reference the same
/// way, so the lookup key agrees. Platform selection and whiteout
/// application come from [`Bundle::from_image`]'s merged unpack.
fn apply_add_oci_image(
    ctx: &BuildCtx,
    state: &mut BuildState,
    image_ref: &str,
    dst: &str,
    lookup_cache: bool,
) -> Result<(), EngineBuildError> {
    let &BuildCtx {
        layout,
        cache,
        architecture,
        ..
    } = ctx;
    let history_line = format!("ADD {image_ref} {dst}");
    reject_traversal("destination", dst)?;

    let reference: oci_client::Reference =
        image_ref.parse().map_err(|e: oci_client::ParseError| {
            EngineBuildError::InvalidReference(image_ref.to_string(), e.to_string())
        })?;
    let canonical = reference.whole();
    let entry = layout.lookup_ref(&canonical)?.ok_or_else(|| {
        EngineBuildError::Registry(umf_oci::registry::RegistryError::NotFound(
            canonical.clone(),
        ))
    })?;

    // Cache lookup, keyed on the resolved manifest digest — a retagged
    // upstream busts the cache through the digest, not the tag.
    let parent = parent_state_hash(state);
    let key = oci_image_add_cache_key(state.compression.media_type(), &parent, &entry.digest, dst);
    if lookup_cache
        && let Some(cached) = cache.lookup(&key)
        && let Some(reused) = layer_from_cache(layout, &cached)?
    {
        info!("engine build: ADD <oci-ref> cache hit (skipping unpack)");
        state.adopt_cached_layer(reused, cached.history_line);
        return Ok(());
    }

    // Materialise the image's merged rootfs (whiteouts applied, platform
    // selected) and copy its contents at `dst` inside a fresh upper-dir.
    let bundle_opts = BundleOptions {
        hostname: "umf-build-add".to_string(),
        rootless: false,
        host_uid: 0,
        host_gid: 0,
        layer_strategy: LayerStrategy::Merge,
        architecture,
    };
    let source_bundle = Bundle::from_image(layout, &canonical, &bundle_opts)?;

    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;
    let dst_dir = path_within_upper(&upper_root, dst);
    crate::fsutil::copy_dir_recursive(source_bundle.rootfs(), &dst_dir)?;

    package_and_cache_upper(state, cache, &key, upper_holder, upper_root, history_line)
}

/// Record a freshly-pushed `layer` in the step cache under `key`. The RUN, ADD,
/// and `ADD --from` handlers all finish with this identical store.
fn store_layer_cache(
    cache: &StepCache,
    key: &str,
    layer: &LayerSource,
    history_line: String,
) -> Result<(), EngineBuildError> {
    cache.store(
        key,
        &CachedStep {
            blob_digest: sha256_digest(&layer.data),
            diff_id: layer.diff_id.clone(),
            media_type: layer.media_type.clone(),
            history_line,
        },
    )?;
    Ok(())
}

/// Package a staged upper-dir into a new layer and cache it — the shared tail of
/// the local `ADD` and `ADD --from=<stage>` handlers.
fn package_and_cache_upper(
    state: &mut BuildState,
    cache: &StepCache,
    key: &str,
    upper_holder: TempDir,
    upper_root: PathBuf,
    history_line: String,
) -> Result<(), EngineBuildError> {
    let persisted = PersistedUpper::from_owned_tempdir(upper_holder, upper_root);
    let layer = state.push_new_layer(persisted, history_line.clone())?;
    store_layer_cache(cache, key, layer, history_line)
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
/// nftables emission lives in the bootable pipeline (where there's a host
/// network stack to firewall), not in the container target's image-config.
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
pub(crate) fn apply_enable(state: &mut BuildState, e: &Enable) {
    let unit = e.service.value.as_str().to_string();
    state.push_metadata_history(format!("ENABLE {unit}"));
    state.pending_units.push(UnitAction {
        op: UnitOp::Enable,
        unit,
    });
}

/// DISABLE → queue a mask/whiteout action.
pub(crate) fn apply_disable(state: &mut BuildState, d: &Disable) {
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

// ── ADD helpers ─────────────────────────────────────────────────────────────

/// Reject an ADD source/destination that would escape its containment root.
///
/// UMF resolves every ADD path relative to a root (the build context, a
/// producing stage's rootfs, or the consumer's upper-dir). A `..` component
/// lets `Path::join` climb out of that root, which would let a recipe read
/// arbitrary host files into a layer (e.g. `ADD ../../etc/passwd /loot`) or
/// write outside the image (e.g. `ADD foo /../../etc/cron.d/x`). This is the
/// builder-side analogue of `umf-oci::materialize`'s `safe_descend` and
/// `umf-compile`'s `rootfs_subpath` containment guards.
fn reject_traversal(kind: &'static str, raw: &str) -> Result<(), EngineBuildError> {
    if Path::new(raw)
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(EngineBuildError::AddPathTraversal {
            kind,
            path: raw.to_string(),
        });
    }
    Ok(())
}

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

#[cfg(test)]
mod tests;
