//! OCI bundle preparation.
//!
//! A [`Bundle`] is what a runc-compatible runtime expects: a directory
//! containing `rootfs/` (the unpacked layer stack) and `config.json` (an
//! OCI runtime-spec document). The bundle is staged in a [`TempDir`] that
//! is deleted when the [`Bundle`] is dropped, so partial builds leave
//! nothing behind.
//!
//! ## Pipeline
//!
//! 1. Resolve `ref_name` against the [`ImageLayout`] → manifest blob.
//! 2. Walk the manifest's layer list, unpacking each gzipped tar into
//!    `rootfs/` in order. OCI whiteouts (`.wh.foo`, `.wh..wh..opq`) are
//!    applied so the final tree matches what the runtime sees.
//! 3. Read the image-config to recover environment, working-dir, and
//!    entrypoint defaults — these populate the OCI runtime-spec's
//!    `process` block.
//! 4. Build an OCI runtime-spec [`oci_spec::runtime::Spec`] with the
//!    rootless namespace set, uid/gid mappings, and a Linux-shaped
//!    capability profile.
//! 5. Serialise the spec to `config.json` next to `rootfs/`.
//!
//! ## What's not here
//!
//! - **Overlay setup.** The bundle's `rootfs` is a flat directory.
//!   Backends that want RUN-step writes to land in a captured upper-dir
//!   (so they can be packaged as a layer) wrap the rootfs with an
//!   [`crate::overlay::Overlay`] before running. Bundle prep stays
//!   target-agnostic.
//! - **Cache reuse.** Each call re-unpacks the layers into a fresh
//!   tempdir. Caching is a future optimisation.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use oci_client::manifest::{OciImageManifest, OciManifest};
use oci_spec::runtime::{
    Capability, LinuxBuilder, LinuxCapabilitiesBuilder, LinuxIdMappingBuilder,
    LinuxNamespaceBuilder, LinuxNamespaceType, MountBuilder, ProcessBuilder, RootBuilder, Spec,
    SpecBuilder, UserBuilder,
};
use serde::Deserialize;
use tempfile::TempDir;
use tracing::{debug, warn};
use umf_oci::registry::ImageLayout;

use crate::erofs::MountedErofsLayers;
use crate::error::EngineError;

/// How the base image's layers are materialised into the read-only lower
/// stack that the build overlays on top of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayerStrategy {
    /// Unpack every layer (merged, with OCI whiteouts applied) into a
    /// single `rootfs/` directory. The lower stack is that one directory.
    /// Used by `umf run` and as the erofs fallback.
    #[default]
    Merge,
    /// Encode each layer as a content-addressed erofs image (cached in
    /// the layout) and mount them read-only as a stacked lower set —
    /// skips the per-build unpack (issue #95). Silently falls back to
    /// [`Self::Merge`] when the host can't encode/mount erofs.
    Erofs,
}

impl LayerStrategy {
    /// Pick the strategy from the `UMF_LAYER_CACHE` environment variable
    /// (`auto` | `erofs` | `unpack`), the single source of truth shared
    /// by `umf build` and `umf run`. `auto` (default) and `erofs` request
    /// [`Self::Erofs`] — `from_image` still falls back to [`Self::Merge`]
    /// when the host can't encode/mount erofs. `unpack` forces
    /// [`Self::Merge`]. An unrecognised value warns and uses `auto`.
    #[must_use]
    pub fn from_env() -> Self {
        match std::env::var("UMF_LAYER_CACHE").as_deref().map(str::trim) {
            Ok("unpack") => Self::Merge,
            Ok("erofs" | "auto" | "") | Err(_) => Self::Erofs,
            Ok(other) => {
                tracing::warn!(
                    value = other,
                    "ignoring unknown UMF_LAYER_CACHE value; using auto (erofs when available)"
                );
                Self::Erofs
            }
        }
    }
}

/// Per-bundle options the caller can override.
#[derive(Debug, Clone)]
pub struct BundleOptions {
    /// Container hostname (`hostname` field in the runtime spec).
    pub hostname: String,
    /// Whether to build a rootless-shaped spec (user namespace + uid/gid
    /// mappings from the host). When `false`, the spec assumes root on
    /// the host and skips the user namespace + mappings.
    pub rootless: bool,
    /// Host uid to map to container uid 0 (rootless only).
    pub host_uid: u32,
    /// Host gid to map to container gid 0 (rootless only).
    pub host_gid: u32,
    /// How to materialise the base image's lower layers. Defaults to
    /// [`LayerStrategy::Merge`] (today's unpack behaviour). The builder
    /// requests [`LayerStrategy::Erofs`] when the host supports it.
    pub layer_strategy: LayerStrategy,
}

impl Default for BundleOptions {
    fn default() -> Self {
        // Pick uid/gid from the current process so rootless tests on a
        // developer machine pick up the developer's identity automatically.
        // Production callers override these to match the build user.
        let (uid, gid) = current_uid_gid();
        Self {
            hostname: "umf-build".to_string(),
            rootless: uid != 0,
            host_uid: uid,
            host_gid: gid,
            layer_strategy: LayerStrategy::default(),
        }
    }
}

/// A prepared OCI bundle on disk.
///
/// Owns a [`TempDir`]; dropping the bundle removes everything.
#[derive(Debug)]
pub struct Bundle {
    /// Drop guard for the bundle's working directory.
    _tempdir: TempDir,
    /// Absolute path to the bundle directory (contains `rootfs/` and
    /// `config.json`).
    path: PathBuf,
    /// Absolute path to the rootfs directory inside the bundle.
    rootfs: PathBuf,
    /// In-memory mutable copy of the runtime spec. Backends mutate this
    /// (to install per-RUN argv / env / cwd) and then call
    /// [`Self::write_spec`] to flush to `config.json`.
    spec: Spec,
    /// The image-config's `Entrypoint` field as pulled from `config.json`.
    /// Kept verbatim so the run-path can distinguish "this came from the
    /// image" from "the caller overrode it" when applying CLI flags.
    image_entrypoint: Vec<String>,
    /// The image-config's `Cmd` field. Same rationale as `image_entrypoint`.
    image_cmd: Vec<String>,
    /// The base image's read-only lower stack, **top → bottom** (newest
    /// layer first). For [`LayerStrategy::Merge`] this is the single
    /// merged `rootfs` directory; for [`LayerStrategy::Erofs`] it's the
    /// per-layer erofs mountpoints. The builder feeds this to its
    /// overlay (see `umf-builder`'s `lower_stack`).
    base_lowers: Vec<PathBuf>,
    /// Drop guard for any mounted erofs layers. `None` under
    /// [`LayerStrategy::Merge`]. Held so the mountpoints in `base_lowers`
    /// stay live for the bundle's lifetime and are unmounted on drop.
    _erofs: Option<MountedErofsLayers>,
}

impl Bundle {
    /// Prepare a bundle from a pulled image already resident in `layout`.
    ///
    /// # Errors
    /// - [`EngineError::ImageNotInLayout`] if `ref_name` isn't indexed.
    /// - [`EngineError::Json`] / [`EngineError::Registry`] if the
    ///   layout's manifest, config, or layer blobs are malformed.
    /// - [`EngineError::LayerCountMismatch`] if the manifest's layer
    ///   count disagrees with the image-config's `rootfs.diff_ids`.
    /// - [`EngineError::UnsupportedLayerMediaType`] for layer
    ///   media-types we don't know how to unpack.
    /// - [`EngineError::Io`] for filesystem errors during the unpack.
    #[tracing::instrument(
        level = "info",
        name = "umf.engine.bundle.prepare",
        skip(layout, options),
        fields(
            ref_name = %ref_name,
            rootless = options.rootless,
        )
    )]
    pub fn from_image(
        layout: &ImageLayout,
        ref_name: &str,
        options: &BundleOptions,
    ) -> Result<Self, EngineError> {
        let entry = layout
            .lookup_ref(ref_name)?
            .ok_or_else(|| EngineError::ImageNotInLayout(ref_name.to_string()))?;

        // Resolve image-index → single-image manifest if necessary. We
        // pick linux/amd64 by default; cross-architecture support
        // (--platform) is a future option on `BundleOptions`.
        use oci_spec::image::{Arch, Os};
        let manifest_bytes = layout.read_blob(&entry.digest)?;
        let manifest: OciImageManifest =
            match serde_json::from_slice::<OciManifest>(&manifest_bytes)? {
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
                            // Fallback: any linux/amd64 (including variant), or any linux,
                            // or any manifest at all — prefer specificity but don't
                            // refuse to run on a single-platform index.
                            index.manifests.iter().find(|m| {
                                m.platform.as_ref().is_some_and(|p| {
                                    p.os == Os::Linux && p.architecture == Arch::Amd64
                                })
                            })
                        })
                        .or_else(|| index.manifests.first())
                        .ok_or_else(|| {
                            EngineError::runtime("image index has no manifests", None)
                        })?;
                    let child_bytes = layout.read_blob(&chosen.digest)?;
                    serde_json::from_slice(&child_bytes)?
                }
            };
        let config_bytes = layout.read_blob(&manifest.config.digest)?;
        let image_config: ImageConfigDoc = serde_json::from_slice(&config_bytes)?;

        let diff_ids_len = image_config.rootfs.diff_ids.len();
        if diff_ids_len != manifest.layers.len() {
            return Err(EngineError::LayerCountMismatch {
                layers: manifest.layers.len(),
                diff_ids: diff_ids_len,
            });
        }

        // Stage the bundle.
        let tempdir = TempDir::new()?;
        let path = tempdir.path().to_path_buf();
        let rootfs = path.join("rootfs");
        fs::create_dir_all(&rootfs)?;

        // Materialise the base image's lower stack per the requested
        // strategy. Erofs is an optional acceleration — any failure (or an
        // unsupported host) falls back to the merged unpack so the build
        // always succeeds.
        let want_erofs = options.layer_strategy == LayerStrategy::Erofs
            && !manifest.layers.is_empty()
            && umf_oci::erofs::encoder_available()
            && crate::erofs::mount_available();

        let (base_lowers, erofs_guard): (Vec<PathBuf>, Option<MountedErofsLayers>) = if want_erofs {
            match Self::mount_erofs_lowers(layout, &manifest, &image_config) {
                Ok((lowers, mounted)) => {
                    debug!(layers = lowers.len(), "bundle base lowers via erofs");
                    (lowers, Some(mounted))
                }
                Err(e) => {
                    warn!(error = %e, "erofs lower setup failed; falling back to unpack");
                    unpack_layers_into(layout, &manifest, &rootfs)?;
                    (vec![rootfs.clone()], None)
                }
            }
        } else {
            unpack_layers_into(layout, &manifest, &rootfs)?;
            (vec![rootfs.clone()], None)
        };

        // Build the runtime spec.
        let spec = build_runtime_spec(&rootfs, &image_config, options)?;

        // Write config.json.
        let config_path = path.join("config.json");
        let config_json = serde_json::to_vec_pretty(&spec).map_err(EngineError::SerialiseSpec)?;
        fs::write(&config_path, &config_json)?;

        Ok(Self {
            _tempdir: tempdir,
            path,
            rootfs,
            spec,
            image_entrypoint: image_config.config.entrypoint.clone(),
            image_cmd: image_config.config.cmd.clone(),
            base_lowers,
            _erofs: erofs_guard,
        })
    }

    /// Encode every base layer to erofs (idempotent, cached) and mount
    /// the images read-only as a stacked lower set, **top → bottom**
    /// (newest layer first — the order overlayfs expects).
    ///
    /// Returns the mountpoint paths plus the [`MountedErofsLayers`] drop
    /// guard that owns them.
    fn mount_erofs_lowers(
        layout: &ImageLayout,
        manifest: &OciImageManifest,
        image_config: &ImageConfigDoc,
    ) -> Result<(Vec<PathBuf>, MountedErofsLayers), EngineError> {
        // Encode in manifest (oldest → newest) order, validating media
        // types as we go (erofs --gzip expects a gzipped tar layer).
        let mut erofs_paths = Vec::with_capacity(manifest.layers.len());
        for (descriptor, diff_id) in manifest.layers.iter().zip(&image_config.rootfs.diff_ids) {
            if !is_supported_layer_media_type(&descriptor.media_type) {
                return Err(EngineError::UnsupportedLayerMediaType(
                    descriptor.media_type.clone(),
                ));
            }
            let p = umf_oci::erofs::ensure_layer_erofs(layout, &descriptor.digest, diff_id)?;
            erofs_paths.push(p);
        }
        // Overlay lowers are top → bottom = newest → oldest.
        erofs_paths.reverse();
        let mounted = MountedErofsLayers::mount(&erofs_paths)?;
        let lowers = mounted
            .mountpoints()
            .iter()
            .map(|p| p.to_path_buf())
            .collect();
        Ok((lowers, mounted))
    }

    /// The image-config's `Entrypoint` field as parsed from the manifest's
    /// config blob. Read-only; already applied to the runtime spec at
    /// bundle creation. The run-path uses this to distinguish "image
    /// default" from "caller override" when constructing the final argv.
    #[must_use]
    pub fn image_entrypoint(&self) -> &[String] {
        &self.image_entrypoint
    }

    /// The image-config's `Cmd` field. Same rationale as
    /// [`Self::image_entrypoint`].
    #[must_use]
    pub fn image_cmd(&self) -> &[String] {
        &self.image_cmd
    }

    /// Take ownership of the bundle's `TempDir`, returning the absolute
    /// path. After this call, the on-disk bundle is no longer
    /// auto-cleaned — the caller is responsible for the directory's
    /// lifecycle. Used by [`crate::run::run_image`] to implement
    /// `--keep-bundle`.
    #[must_use]
    pub fn into_persistent(self) -> PathBuf {
        let path = self.path.clone();
        // Intentional leak: relinquish the TempDir's drop-time cleanup
        // so the directory survives. The user asked for it; they own
        // the cleanup.
        std::mem::forget(self._tempdir);
        path
    }

    /// Absolute path to the bundle root (contains `rootfs/` + `config.json`).
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Absolute path to the bundle's rootfs directory.
    ///
    /// Under [`LayerStrategy::Erofs`] this directory is empty — the base
    /// image lives in the erofs lowers ([`Self::base_lowers`]) instead.
    #[must_use]
    pub fn rootfs(&self) -> &Path {
        &self.rootfs
    }

    /// The base image's read-only lower stack, **top → bottom** (newest
    /// layer first). Either the single merged `rootfs` directory
    /// ([`LayerStrategy::Merge`]) or the per-layer erofs mountpoints
    /// ([`LayerStrategy::Erofs`]). Callers stack their own RUN/ADD
    /// upper-dirs on top of these to form the overlay lower list.
    #[must_use]
    pub fn base_lowers(&self) -> Vec<&Path> {
        self.base_lowers.iter().map(PathBuf::as_path).collect()
    }

    /// Whether the base image was materialised as mounted erofs layers
    /// ([`LayerStrategy::Erofs`]) rather than a merged `rootfs` directory.
    /// When `true`, `base_lowers()` are **read-only** mounts — a consumer
    /// that needs a writable root (e.g. `umf run`) must wrap them in an
    /// overlay with its own upper rather than writing to them directly.
    #[must_use]
    pub fn uses_erofs_lowers(&self) -> bool {
        self._erofs.is_some()
    }

    /// The current runtime spec (in-memory, may not match `config.json`
    /// on disk if [`Self::write_spec`] hasn't been called since the
    /// last mutation).
    #[must_use]
    pub fn spec(&self) -> &Spec {
        &self.spec
    }

    /// Mutable handle to the runtime spec. Backends use this to install
    /// per-RUN process args / env / cwd / user before launching the
    /// container, then call [`Self::write_spec`].
    pub fn spec_mut(&mut self) -> &mut Spec {
        &mut self.spec
    }

    /// Flush the in-memory spec to `config.json` on disk.
    ///
    /// # Errors
    /// JSON serialisation or filesystem write failure.
    pub fn write_spec(&self) -> Result<(), EngineError> {
        let config_path = self.path.join("config.json");
        let bytes = serde_json::to_vec_pretty(&self.spec).map_err(EngineError::SerialiseSpec)?;
        fs::write(config_path, bytes)?;
        Ok(())
    }

    /// Override the runtime spec's `root.path` to point at `path` instead
    /// of the bundle's own unpacked rootfs.
    ///
    /// Used when the caller wraps the rootfs in an overlay (or any other
    /// stacking layer) before handing the bundle to a runtime backend.
    /// Callers should follow this with [`Self::write_spec`] to flush the
    /// change before the runtime reads `config.json`.
    ///
    /// # Errors
    /// `RootBuilder` rejects the path (should not happen with any valid
    /// path; surfaced for safety).
    pub fn set_root_path(&mut self, path: &Path) -> Result<(), EngineError> {
        use oci_spec::runtime::RootBuilder;
        let root = RootBuilder::default()
            .path(path.to_path_buf())
            .readonly(false)
            .build()
            .map_err(|e| {
                EngineError::runtime(
                    format!("RootBuilder rejected `{}`: {e}", path.display()),
                    None,
                )
            })?;
        self.spec.set_root(Some(root));
        Ok(())
    }
}

// ── Layer unpacking with OCI whiteout support ───────────────────────────────

/// OCI image-spec layer media-types we know how to unpack.
fn is_supported_layer_media_type(media_type: &str) -> bool {
    matches!(
        media_type,
        oci_client::manifest::IMAGE_LAYER_GZIP_MEDIA_TYPE
            | "application/vnd.docker.image.rootfs.diff.tar.gzip"
    )
}

/// Unpack every layer of `manifest` into `dst` in manifest order
/// (oldest base layer first), applying OCI whiteouts so the merged tree
/// matches what a runtime would see. This is the [`LayerStrategy::Merge`]
/// path (and the erofs fallback).
fn unpack_layers_into(
    layout: &ImageLayout,
    manifest: &OciImageManifest,
    dst: &Path,
) -> Result<(), EngineError> {
    for descriptor in &manifest.layers {
        if !is_supported_layer_media_type(&descriptor.media_type) {
            return Err(EngineError::UnsupportedLayerMediaType(
                descriptor.media_type.clone(),
            ));
        }
        let blob = layout.read_blob(&descriptor.digest)?;
        unpack_layer_into(&blob, dst)?;
        debug!(
            "unpacked layer {} ({} bytes) into bundle rootfs",
            descriptor.digest,
            blob.len(),
        );
    }
    Ok(())
}

/// Unpack `blob` (a gzipped tar) into `dst`, applying OCI whiteouts.
///
/// Whiteout rules per the image-spec layer-filesystem changes section:
///
/// - `.wh.<name>` in a directory ⇒ delete `<name>` from the lower stack.
/// - `.wh..wh..opq` in a directory ⇒ this directory becomes "opaque":
///   discard all lower entries in this directory before unpacking the
///   rest of the layer's entries for it.
///
/// Both markers themselves are *not* written to disk.
fn unpack_layer_into(blob: &[u8], dst: &Path) -> Result<(), EngineError> {
    // First pass: collect whiteout markers so we can apply them before
    // unpacking the layer's normal entries. Two-pass keeps the logic
    // simple and avoids order-of-iteration surprises.
    let mut whiteouts: Vec<PathBuf> = Vec::new();
    let mut opaques: BTreeSet<PathBuf> = BTreeSet::new();
    {
        let mut archive = tar::Archive::new(GzDecoder::new(blob));
        for entry in archive.entries()? {
            let entry = entry?;
            let raw_path = entry.path()?;
            if !is_contained(&raw_path) {
                tracing::warn!(
                    path = %raw_path.display(),
                    "skipping layer entry whose path escapes the rootfs"
                );
                continue;
            }
            let Some(name) = raw_path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".wh..wh..opq" {
                if let Some(parent) = raw_path.parent() {
                    opaques.insert(parent.to_path_buf());
                }
            } else if let Some(stripped) = name.strip_prefix(".wh.") {
                if let Some(parent) = raw_path.parent() {
                    whiteouts.push(parent.join(stripped));
                } else {
                    whiteouts.push(PathBuf::from(stripped));
                }
            }
        }
    }

    // Apply opaques first (clear lower-stack content), then whiteouts. Resolve
    // each target with `descend_no_symlink` so a layer-planted symlink in a
    // parent component can't make the delete escape `dst` into the host (the
    // `.join` + `is_dir`/`exists` here would otherwise follow it).
    for opaque in &opaques {
        // `false`: the opaque dir must be real — `read_dir` follows a final
        // symlink, so a symlinked opaque target is skipped, not cleared.
        if let Some(target) = descend_no_symlink(dst, opaque, false)? {
            if target.is_dir() {
                for entry in fs::read_dir(&target)? {
                    let entry = entry?;
                    remove_path(&entry.path())?;
                }
            }
        }
    }
    for whiteout in &whiteouts {
        // `true`: the victim itself may be a symlink (a whiteout replacing a
        // symlink entry) — `remove_path` unlinks it directly without following.
        if let Some(target) = descend_no_symlink(dst, whiteout, true)? {
            remove_path(&target)?;
        }
    }

    // Second pass: unpack the layer's regular entries, skipping whiteout
    // markers themselves.
    let mut archive = tar::Archive::new(GzDecoder::new(blob));
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_overwrite(true);
    for entry in archive.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.into_owned();
        if !is_contained(&raw_path) {
            // Already warned in the whiteout pass; never write outside dst.
            continue;
        }
        let Some(name) = raw_path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if name == ".wh..wh..opq" || name.starts_with(".wh.") {
            continue;
        }
        // `unpack_in` resolves the entry path against `dst`, refusing (and
        // returning `Ok(false)`) any entry that would escape it — the
        // traversal-safe counterpart to `unpack`, which the `tar` crate
        // documents as performing no such check. It also creates the
        // needed intermediate directories under `dst`. The `is_contained`
        // gate above is belt-and-suspenders for the same property.
        if !entry.unpack_in(dst)? {
            tracing::warn!(
                path = %raw_path.display(),
                "tar refused to unpack layer entry (path escaped rootfs)"
            );
        }
    }

    Ok(())
}

/// Reject paths that would escape the unpack root. OCI layer tarballs are
/// untrusted input (pulled from a registry), so every path we derive from
/// one — whether to write a file or to apply a whiteout removal under
/// `dst` — must be a pure relative descent: no `..` parent-escapes, no
/// absolute root, no platform prefix.
fn is_contained(path: &Path) -> bool {
    use std::path::Component;
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Resolve a whiteout target *inside* `dst`, refusing to traverse symlinks.
///
/// `is_contained` rejects `..`/absolute components, but a whiteout under a
/// directory that an earlier layer entry made a *symlink* (`evil -> /host`)
/// would still let `is_dir`/`exists`/`remove_*` follow it out of `dst` and
/// delete host files. This walks the path component by component and returns
/// `None` (skip the delete) if any **intermediate** component is a symlink, or
/// any component is missing. `allow_final_symlink` permits the last component to
/// be a symlink (a whiteout that unlinks a symlink entry directly); the opaque
/// clear passes `false` because `read_dir` follows a final symlink.
fn descend_no_symlink(
    dst: &Path,
    rel: &Path,
    allow_final_symlink: bool,
) -> Result<Option<PathBuf>, EngineError> {
    use std::path::Component;
    let mut normals = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => normals.push(c),
            Component::CurDir => {}
            // `is_contained` already rejected these at collection time; treat
            // defensively as "not safe to descend".
            _ => return Ok(None),
        }
    }
    let mut cur = dst.to_path_buf();
    for (i, c) in normals.iter().enumerate() {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let is_final = i + 1 == normals.len();
                return Ok((is_final && allow_final_symlink).then_some(cur));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(EngineError::from(e)),
        }
    }
    Ok(Some(cur))
}

fn remove_path(p: &Path) -> Result<(), EngineError> {
    let meta = fs::symlink_metadata(p)?;
    if meta.is_dir() {
        fs::remove_dir_all(p)?;
    } else {
        fs::remove_file(p)?;
    }
    Ok(())
}

// ── OCI runtime spec construction ───────────────────────────────────────────

/// Build a sensible default runtime spec.
///
/// The spec is intentionally conservative — capabilities are limited to
/// the AUDIT/CHOWN/DAC/FOWNER/FSETID/KILL/MKNOD/NET_BIND/NET_RAW/SETFCAP
/// /SETGID/SETPCAP/SETUID/SYS_CHROOT bounding set (the conventional
/// container-runtime default). No CAP_SYS_ADMIN, no SYS_MODULE, no
/// SYS_TIME. `noNewPrivileges` is on. The rootless path includes a
/// user namespace with a single-id mapping (host uid → container uid
/// 0); the rootful path drops the user namespace and assumes the
/// runtime supplies root privileges.
fn build_runtime_spec(
    rootfs: &Path,
    image_config: &ImageConfigDoc,
    options: &BundleOptions,
) -> Result<Spec, EngineError> {
    let env = if image_config.config.env.is_empty() {
        vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string()]
    } else {
        image_config.config.env.clone()
    };
    let cwd = if image_config.config.working_dir.is_empty() {
        "/".to_string()
    } else {
        image_config.config.working_dir.clone()
    };

    // The args populated here are placeholders — backends overwrite them
    // via `Bundle::spec_mut()` before each RUN step. We seed them from the
    // image's Entrypoint+Cmd so a bundle is still runnable as-is (useful
    // for `bundle.spec().process()` smoke checks).
    let args = if image_config.config.entrypoint.is_empty() && image_config.config.cmd.is_empty() {
        vec!["/bin/sh".to_string()]
    } else {
        let mut combined = image_config.config.entrypoint.clone();
        combined.extend(image_config.config.cmd.iter().cloned());
        combined
    };

    let user = UserBuilder::default()
        .uid(0_u32)
        .gid(0_u32)
        .build()
        .map_err(spec_build_error)?;

    let caps_default = default_caps();
    let capabilities = LinuxCapabilitiesBuilder::default()
        .bounding(caps_default.clone())
        .effective(caps_default.clone())
        .inheritable(caps_default.clone())
        .permitted(caps_default.clone())
        .ambient(caps_default)
        .build()
        .map_err(spec_build_error)?;

    let process = ProcessBuilder::default()
        .terminal(false)
        .user(user)
        .args(args)
        .env(env)
        .cwd(cwd)
        .capabilities(capabilities)
        .no_new_privileges(true)
        .build()
        .map_err(spec_build_error)?;

    let root = RootBuilder::default()
        .path(rootfs)
        .readonly(false)
        .build()
        .map_err(spec_build_error)?;

    let mounts = standard_mounts()?;

    let mut namespaces = vec![
        LinuxNamespaceBuilder::default()
            .typ(LinuxNamespaceType::Pid)
            .build()
            .map_err(spec_build_error)?,
        LinuxNamespaceBuilder::default()
            .typ(LinuxNamespaceType::Network)
            .build()
            .map_err(spec_build_error)?,
        LinuxNamespaceBuilder::default()
            .typ(LinuxNamespaceType::Ipc)
            .build()
            .map_err(spec_build_error)?,
        LinuxNamespaceBuilder::default()
            .typ(LinuxNamespaceType::Uts)
            .build()
            .map_err(spec_build_error)?,
        LinuxNamespaceBuilder::default()
            .typ(LinuxNamespaceType::Mount)
            .build()
            .map_err(spec_build_error)?,
    ];
    let mut linux_builder = LinuxBuilder::default();
    if options.rootless {
        namespaces.push(
            LinuxNamespaceBuilder::default()
                .typ(LinuxNamespaceType::User)
                .build()
                .map_err(spec_build_error)?,
        );
        let uid_map = LinuxIdMappingBuilder::default()
            .container_id(0_u32)
            .host_id(options.host_uid)
            .size(1_u32)
            .build()
            .map_err(spec_build_error)?;
        let gid_map = LinuxIdMappingBuilder::default()
            .container_id(0_u32)
            .host_id(options.host_gid)
            .size(1_u32)
            .build()
            .map_err(spec_build_error)?;
        linux_builder = linux_builder
            .uid_mappings(vec![uid_map])
            .gid_mappings(vec![gid_map]);
    }
    let linux = linux_builder
        .namespaces(namespaces)
        .build()
        .map_err(spec_build_error)?;

    let spec = SpecBuilder::default()
        .version("1.0.2-dev")
        .hostname(options.hostname.clone())
        .root(root)
        .process(process)
        .mounts(mounts)
        .linux(linux)
        .build()
        .map_err(spec_build_error)?;
    Ok(spec)
}

fn spec_build_error<E: std::fmt::Display>(err: E) -> EngineError {
    EngineError::runtime(format!("spec builder rejected the input: {err}"), None)
}

fn default_caps() -> HashSet<Capability> {
    [
        Capability::AuditWrite,
        Capability::Chown,
        Capability::DacOverride,
        Capability::Fowner,
        Capability::Fsetid,
        Capability::Kill,
        Capability::Mknod,
        Capability::NetBindService,
        Capability::NetRaw,
        Capability::Setfcap,
        Capability::Setgid,
        Capability::Setpcap,
        Capability::Setuid,
        Capability::SysChroot,
    ]
    .into_iter()
    .collect()
}

fn standard_mounts() -> Result<Vec<oci_spec::runtime::Mount>, EngineError> {
    fn mount(
        destination: &str,
        typ: &str,
        source: &str,
        options: &[&str],
    ) -> Result<oci_spec::runtime::Mount, EngineError> {
        MountBuilder::default()
            .destination(destination)
            .typ(typ.to_string())
            .source(source)
            .options(options.iter().map(|s| (*s).to_string()).collect::<Vec<_>>())
            .build()
            .map_err(spec_build_error)
    }
    Ok(vec![
        mount("/proc", "proc", "proc", &[])?,
        mount(
            "/dev",
            "tmpfs",
            "tmpfs",
            &["nosuid", "strictatime", "mode=755", "size=65536k"],
        )?,
        mount(
            "/dev/pts",
            "devpts",
            "devpts",
            &[
                "nosuid",
                "noexec",
                "newinstance",
                "ptmxmode=0666",
                "mode=0620",
            ],
        )?,
        mount(
            "/dev/shm",
            "tmpfs",
            "shm",
            &["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"],
        )?,
        mount(
            "/dev/mqueue",
            "mqueue",
            "mqueue",
            &["nosuid", "noexec", "nodev"],
        )?,
        mount(
            "/sys",
            "none",
            "/sys",
            &["rbind", "nosuid", "noexec", "nodev", "ro"],
        )?,
    ])
}

// ── Minimal image-config shape we read ──────────────────────────────────────

#[derive(Debug, Default, Deserialize)]
struct ImageConfigDoc {
    #[serde(default)]
    config: ImageConfigSection,
    #[serde(default)]
    rootfs: RootfsSection,
}

#[derive(Debug, Default, Deserialize)]
struct ImageConfigSection {
    #[serde(default, rename = "Env")]
    env: Vec<String>,
    #[serde(default, rename = "Entrypoint")]
    entrypoint: Vec<String>,
    #[serde(default, rename = "Cmd")]
    cmd: Vec<String>,
    #[serde(default, rename = "WorkingDir")]
    working_dir: String,
}

#[derive(Debug, Default, Deserialize)]
struct RootfsSection {
    #[serde(default)]
    diff_ids: Vec<String>,
}

// ── uid/gid lookup ──────────────────────────────────────────────────────────

#[cfg(unix)]
fn current_uid_gid() -> (u32, u32) {
    (
        nix::unistd::getuid().as_raw(),
        nix::unistd::getgid().as_raw(),
    )
}

#[cfg(not(unix))]
fn current_uid_gid() -> (u32, u32) {
    (0, 0)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn supported_layer_media_types() {
        assert!(is_supported_layer_media_type(
            oci_client::manifest::IMAGE_LAYER_GZIP_MEDIA_TYPE
        ));
        assert!(is_supported_layer_media_type(
            "application/vnd.docker.image.rootfs.diff.tar.gzip"
        ));
        assert!(!is_supported_layer_media_type(
            "application/vnd.oci.image.layer.v1.tar"
        ));
    }

    #[test]
    fn default_caps_excludes_dangerous_ones() {
        let caps = default_caps();
        assert!(!caps.contains(&Capability::SysAdmin));
        assert!(!caps.contains(&Capability::SysModule));
        assert!(!caps.contains(&Capability::SysTime));
    }

    /// Build a tiny gzipped tar carrying one regular file at the requested
    /// path. Sufficient for unit-testing the layer unpacker without a real
    /// OCI image around.
    fn synth_layer_with(file: &str, contents: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_gnu();
            header.set_path(file).expect("set tar path");
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append(&header, contents).expect("append tar entry");
            builder.finish().expect("finish tar");
        }
        let mut out = Vec::new();
        let mut enc = GzEncoder::new(&mut out, Compression::default());
        use std::io::Write as _;
        enc.write_all(&tar_bytes).expect("gz write");
        enc.finish().expect("gz finish");
        out
    }

    /// Like [`synth_layer_with`] but writes `name` *raw* into the tar
    /// header, bypassing `Header::set_path` (which refuses `..`). Forges
    /// the hostile entry a malicious layer would carry.
    fn synth_layer_raw_name(name: &str, contents: &[u8]) -> Vec<u8> {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_mode(0o644);
            header.set_size(contents.len() as u64);
            // Stamp the path bytes straight into the 100-byte name field,
            // sidestepping `set_path`'s `..` guard, then fix the checksum.
            let raw = header.as_mut_bytes();
            let nb = name.as_bytes();
            raw[..nb.len()].copy_from_slice(nb);
            header.set_cksum();
            builder.append(&header, contents).expect("append raw entry");
            builder.finish().expect("finish tar");
        }
        let mut out = Vec::new();
        let mut enc = GzEncoder::new(&mut out, Compression::default());
        enc.write_all(&tar_bytes).expect("gz write");
        enc.finish().expect("gz finish");
        out
    }

    #[test]
    fn is_contained_rejects_escapes() {
        assert!(is_contained(Path::new("usr/local/bin/hi")));
        assert!(is_contained(Path::new("./etc/foo")));
        assert!(!is_contained(Path::new("../escape.txt")));
        assert!(!is_contained(Path::new("foo/../../escape")));
        assert!(!is_contained(Path::new("/etc/passwd")));
    }

    #[test]
    fn unpacks_a_simple_layer() {
        let dst = TempDir::new().expect("tempdir");
        let blob = synth_layer_with("usr/local/bin/hi", b"echo hi\n");
        unpack_layer_into(&blob, dst.path()).expect("unpack");
        let contents = fs::read(dst.path().join("usr/local/bin/hi")).expect("read");
        assert_eq!(contents, b"echo hi\n");
    }

    #[test]
    fn applies_a_whiteout_marker() {
        let dst = TempDir::new().expect("tempdir");
        // Lower layer: create a file we'll later whiteout.
        fs::create_dir_all(dst.path().join("etc")).expect("mkdir");
        fs::write(dst.path().join("etc/foo"), b"lower").expect("write lower");

        // Upper layer: a whiteout marker for etc/foo.
        let blob = synth_layer_with("etc/.wh.foo", b"");
        unpack_layer_into(&blob, dst.path()).expect("unpack");

        assert!(
            !dst.path().join("etc/foo").exists(),
            "whiteout should remove etc/foo"
        );
    }

    #[test]
    fn applies_an_opaque_marker() {
        let dst = TempDir::new().expect("tempdir");
        // Lower layer: a populated directory.
        fs::create_dir_all(dst.path().join("var/lib")).expect("mkdir");
        fs::write(dst.path().join("var/lib/old.txt"), b"lower").expect("write lower");

        // Upper layer: opaque marker + a new file in the same dir.
        // Two synth layers concatenated would be cleaner, but the unpacker
        // already handles whiteouts before regular entries so we can stage
        // them sequentially.
        let opaque = synth_layer_with("var/lib/.wh..wh..opq", b"");
        unpack_layer_into(&opaque, dst.path()).expect("unpack opaque");
        assert!(
            !dst.path().join("var/lib/old.txt").exists(),
            "opaque marker should clear lower entries"
        );

        let upper = synth_layer_with("var/lib/new.txt", b"upper");
        unpack_layer_into(&upper, dst.path()).expect("unpack upper");
        let contents = fs::read(dst.path().join("var/lib/new.txt")).expect("read upper");
        assert_eq!(contents, b"upper");
    }

    #[test]
    fn refuses_path_traversal_entry() {
        // `dst` is a *subdir* of `outer` so a `../` escape would land in
        // `outer` where we can detect it without touching the real fs.
        let outer = TempDir::new().expect("tempdir");
        let dst = outer.path().join("rootfs");
        fs::create_dir_all(&dst).expect("mkdir rootfs");

        // A hostile layer entry trying to climb out of the rootfs.
        let blob = synth_layer_raw_name("../escape.txt", b"pwned");

        // Unpack succeeds — the unsafe entry is skipped, not fatal.
        unpack_layer_into(&blob, &dst).expect("unpack should skip the unsafe entry");

        assert!(
            !outer.path().join("escape.txt").exists(),
            "traversal entry escaped the rootfs into the parent dir"
        );
        assert!(
            !dst.join("escape.txt").exists(),
            "traversal entry should not be written inside the rootfs either"
        );
    }

    /// SECURITY: a whiteout whose path traverses a layer-planted symlink must
    /// not delete files outside the rootfs (the delete must not follow the
    /// symlink off-tree).
    #[test]
    fn whiteout_through_symlink_does_not_escape_rootfs() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write as _;

        let sentinel = TempDir::new().expect("tempdir");
        fs::write(sentinel.path().join("victim"), b"host").expect("write");
        fs::write(sentinel.path().join("bystander"), b"host").expect("write");

        // Malicious layer: symlink `evil` -> <sentinel>, then whiteout + opaque
        // markers under `evil/` that would follow the symlink during the delete.
        let mut tar_bytes = Vec::new();
        {
            let mut b = tar::Builder::new(&mut tar_bytes);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "evil", sentinel.path())
                .expect("symlink entry");
            for marker in ["evil/.wh..wh..opq", "evil/.wh.victim"] {
                let mut m = tar::Header::new_gnu();
                m.set_entry_type(tar::EntryType::Regular);
                m.set_size(0);
                m.set_mode(0o644);
                m.set_cksum();
                b.append_data(&mut m, marker, std::io::empty())
                    .expect("marker entry");
            }
            b.finish().expect("finish");
        }
        let mut blob = Vec::new();
        let mut enc = GzEncoder::new(&mut blob, Compression::default());
        enc.write_all(&tar_bytes).expect("gz");
        enc.finish().expect("gz finish");

        let dst = TempDir::new().expect("tempdir");
        let _ = unpack_layer_into(&blob, dst.path());

        assert!(
            sentinel.path().join("victim").exists(),
            "whiteout escaped: host file under a symlinked dir was deleted"
        );
        assert!(
            sentinel.path().join("bystander").exists(),
            "opaque escaped: host dir contents were cleared"
        );
    }

    #[test]
    fn unsupported_media_type_is_rejected() {
        let layout_dir = TempDir::new().expect("tempdir");
        let layout = ImageLayout::init(layout_dir.path()).expect("init");

        // Forge a minimal manifest with an unsupported media-type.
        let cfg = serde_json::json!({
            "architecture": "amd64",
            "os": "linux",
            "config": {},
            "rootfs": {"type": "layers", "diff_ids": ["sha256:deadbeef"]}
        });
        let cfg_bytes = serde_json::to_vec(&cfg).expect("json");
        let cfg_digest = layout.write_blob(&cfg_bytes).expect("write cfg");

        // Dummy layer blob.
        let layer_bytes = b"not really a tar".to_vec();
        let layer_digest = layout.write_blob(&layer_bytes).expect("write layer");

        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {
                "mediaType": "application/vnd.oci.image.config.v1+json",
                "digest": cfg_digest,
                "size": cfg_bytes.len(),
            },
            "layers": [{
                "mediaType": "application/vnd.oci.image.layer.v1.tar",
                "digest": layer_digest,
                "size": layer_bytes.len(),
            }],
        });
        let manifest_bytes = serde_json::to_vec(&manifest).expect("json");
        let manifest_digest = layout.write_blob(&manifest_bytes).expect("write manifest");
        let entry = oci_client::manifest::ImageIndexEntry {
            media_type: "application/vnd.oci.image.manifest.v1+json".to_string(),
            digest: manifest_digest,
            size: manifest_bytes.len() as i64,
            platform: None,
            annotations: None,
        };
        layout
            .upsert_ref("example.invalid/x:1", entry)
            .expect("upsert ref");

        let err = Bundle::from_image(&layout, "example.invalid/x:1", &BundleOptions::default())
            .expect_err("uncompressed layer should be rejected");
        match err {
            EngineError::UnsupportedLayerMediaType(mt) => {
                assert_eq!(mt, "application/vnd.oci.image.layer.v1.tar");
            }
            other => panic!("expected UnsupportedLayerMediaType, got {other:?}"),
        }
    }
}
