//! Container RUN backend.
//!
//! Executes one `RUN` directive by shelling out to a Docker-compatible
//! container runtime (`docker` or `podman`). Each call produces a
//! [`LayerSource`] containing only the filesystem changes the RUN made — the
//! same layer model Docker uses.
//!
//! Two entry points, layered:
//!
//! * [`run_step_runtime`] — base image is already known to the runtime
//!   (because the caller pre-pulled or pre-loaded it). The function builds a
//!   minimal `FROM <base>\nRUN <command>` Dockerfile, builds it, exports the
//!   new image as an OCI archive, and returns the top layer.
//! * [`run_step_layout`] — base image lives in our [`ImageLayout`]. The
//!   function builds a self-contained OCI archive from the layout via
//!   [`load_image_from_layout`], hands the resulting tag to
//!   [`run_step_runtime`], and returns its result.
//!
//! Layer cache (optional): keyed on (base id, command, env). On a cache hit
//! the function returns the cached [`LayerSource`] without invoking the
//! runtime at all.
//!
//! The Docker runtime is a required *runtime* dependency for the container
//! target — it is not a *resolution* dependency (UMF artifacts can still be
//! resolved from registries, caches, or built from source without a daemon).

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;

use bytes::Bytes;
use oci_client::manifest::{
    IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_LAYER_MEDIA_TYPE, IMAGE_MANIFEST_MEDIA_TYPE,
    ImageIndexEntry, OCI_IMAGE_INDEX_MEDIA_TYPE, OCI_IMAGE_MEDIA_TYPE, OciImageIndex,
    OciImageManifest,
};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;
use thiserror::Error;
use tokio::process::Command;

use umf_oci::image::LayerSource;
use umf_oci::registry::ImageLayout;
use umf_oci::registry::error::RegistryError;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by the container RUN backend.
#[derive(Debug, Error)]
pub enum RunnerError {
    /// No `docker` or `podman` binary on `PATH`.
    #[error("no container runtime found (looked for docker, podman)")]
    NoRuntimeFound,

    /// Failed to spawn the runtime process.
    #[error("spawn {bin}: {err}")]
    Spawn {
        /// Binary name that failed to spawn.
        bin: String,
        /// Underlying I/O error.
        err: std::io::Error,
    },

    /// Runtime invocation exited non-zero.
    #[error(
        "`{summary}` exited with status {status}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    )]
    NonZeroExit {
        /// Short description of the command that failed.
        summary: String,
        /// Exit status the runtime returned.
        status: std::process::ExitStatus,
        /// Captured stdout.
        stdout: String,
        /// Captured stderr.
        stderr: String,
    },

    /// A reference was not in the layout's `index.json`.
    #[error("ref {0:?} not in layout")]
    NotInLayout(String),

    /// An OCI archive was missing an expected member.
    #[error("OCI archive malformed: {0}")]
    MalformedArchive(String),

    /// Could not parse the runtime's stdout in the expected form.
    #[error("unable to parse runtime output: {0}")]
    UnparsableOutput(String),

    /// Layout-side error (blob missing, digest mismatch, …).
    #[error("registry layout: {0}")]
    Registry(#[from] RegistryError),

    /// Filesystem error.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),

    /// JSON encode/decode of an OCI manifest or index.
    #[error("OCI document: {0}")]
    Json(#[from] serde_json::Error),
}

// ── Public types ────────────────────────────────────────────────────────────

/// A handle to a docker-compatible container runtime located on the host.
///
/// Construct with [`ContainerRunner::detect`].
#[derive(Debug, Clone)]
pub struct ContainerRunner {
    binary: PathBuf,
    flavor: RuntimeFlavor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuntimeFlavor {
    Docker,
    Podman,
}

impl ContainerRunner {
    /// Locate a docker-compatible runtime on `PATH`.
    ///
    /// Probes for `docker` first, then `podman`. Returns
    /// [`RunnerError::NoRuntimeFound`] if neither is available.
    pub fn detect() -> Result<Self, RunnerError> {
        for (name, flavor) in [
            ("docker", RuntimeFlavor::Docker),
            ("podman", RuntimeFlavor::Podman),
        ] {
            if let Some(path) = which_on_path(name) {
                return Ok(Self {
                    binary: path,
                    flavor,
                });
            }
        }
        Err(RunnerError::NoRuntimeFound)
    }

    /// Filesystem path to the runtime binary.
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    /// Returns `"docker"` or `"podman"` depending on which runtime was found.
    pub fn name(&self) -> &'static str {
        match self.flavor {
            RuntimeFlavor::Docker => "docker",
            RuntimeFlavor::Podman => "podman",
        }
    }
}

fn which_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// State that propagates across RUN steps and influences each command's
/// execution: environment, user, working directory, shell.
///
/// `ENV` directives mutate `env`; `USER`, `WORKDIR`, `SHELL` mutate the
/// matching fields. The state is passed by reference into each
/// [`run_step_runtime`] / [`run_step_layout`] call.
#[derive(Debug, Clone, Default)]
pub struct RunState {
    /// `KEY=VALUE` form — stable ordering via [`BTreeMap`].
    pub env: BTreeMap<String, String>,
    /// User identity for the RUN (UID, "name", "uid:gid", …).
    pub user: Option<String>,
    /// Working directory for the RUN.
    pub working_dir: Option<String>,
    /// Shell invocation prefix for shell-form RUNs. Defaults to
    /// `["/bin/sh", "-c"]` when `None`.
    pub shell: Option<Vec<String>>,
}

impl RunState {
    /// Shell prefix to use for shell-form RUNs — caller-supplied or the
    /// `/bin/sh -c` default.
    pub fn shell_prefix(&self) -> Vec<String> {
        self.shell
            .clone()
            .unwrap_or_else(|| vec!["/bin/sh".to_string(), "-c".to_string()])
    }
}

/// One RUN command.
#[derive(Debug, Clone)]
pub enum RunCommand {
    /// Shell form — the string is passed to `<shell> -c <string>`.
    Shell(String),
    /// Exec form — argv passed directly without shell interpretation.
    Exec(Vec<String>),
}

impl RunCommand {
    fn cache_key_str(&self) -> String {
        match self {
            Self::Shell(s) => format!("shell:{s}"),
            Self::Exec(a) => format!("exec:{}", a.join("\u{0}")),
        }
    }
}

// ── Layout ↔ runtime bridge ─────────────────────────────────────────────────

/// Export the image at `base_ref` from `layout` to a self-contained OCI
/// archive, then `docker load` it. Returns the tag the runtime assigned.
pub async fn load_image_from_layout(
    runner: &ContainerRunner,
    layout: &ImageLayout,
    base_ref: &str,
) -> Result<String, RunnerError> {
    let entry = layout
        .lookup_ref(base_ref)?
        .ok_or_else(|| RunnerError::NotInLayout(base_ref.to_string()))?;

    let scratch = TempDir::new()?;
    let archive_path = scratch.path().join("base.oci.tar");

    // Deterministic, repository-safe ref name for the loaded image. Use the
    // manifest digest so the same image always loads as the same tag and
    // repeated loads are no-ops at the runtime level.
    let tag = format!("umf-base:{}", short_digest(&entry.digest));

    export_oci_archive(layout, &entry.digest, &archive_path, &tag)?;
    runtime_load(runner, &archive_path).await?;

    Ok(tag)
}

fn export_oci_archive(
    layout: &ImageLayout,
    manifest_digest: &str,
    output: &Path,
    image_ref: &str,
) -> Result<(), RunnerError> {
    let manifest_bytes = layout.read_blob(manifest_digest)?;
    let manifest: OciImageManifest = serde_json::from_slice(&manifest_bytes)?;

    let file = File::create(output)?;
    let mut builder = tar::Builder::new(file);
    builder.mode(tar::HeaderMode::Deterministic);

    append_tar_bytes(&mut builder, "oci-layout", OCI_LAYOUT_MARKER)?;
    append_tar_bytes(
        &mut builder,
        &blob_member_path(manifest_digest)?,
        &manifest_bytes,
    )?;

    let config_bytes = layout.read_blob(&manifest.config.digest)?;
    append_tar_bytes(
        &mut builder,
        &blob_member_path(&manifest.config.digest)?,
        &config_bytes,
    )?;

    for layer in &manifest.layers {
        let layer_bytes = layout.read_blob(&layer.digest)?;
        append_tar_bytes(
            &mut builder,
            &blob_member_path(&layer.digest)?,
            &layer_bytes,
        )?;
    }

    let mut annotations = BTreeMap::new();
    annotations.insert(
        "org.opencontainers.image.ref.name".to_string(),
        image_ref.to_string(),
    );
    let index = OciImageIndex {
        schema_version: 2,
        media_type: Some(OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
        manifests: vec![ImageIndexEntry {
            media_type: manifest
                .media_type
                .clone()
                .unwrap_or_else(|| OCI_IMAGE_MEDIA_TYPE.to_string()),
            digest: manifest_digest.to_string(),
            size: manifest_bytes.len() as i64,
            platform: None,
            annotations: Some(annotations),
        }],
        artifact_type: None,
        annotations: None,
    };
    let index_bytes = serde_json::to_vec(&index)?;
    append_tar_bytes(&mut builder, "index.json", &index_bytes)?;

    builder.finish()?;
    Ok(())
}

const OCI_LAYOUT_MARKER: &[u8] = br#"{"imageLayoutVersion":"1.0.0"}"#;

fn blob_member_path(digest: &str) -> Result<String, RunnerError> {
    let hex = digest
        .strip_prefix("sha256:")
        .ok_or_else(|| RunnerError::MalformedArchive(format!("not sha256: {digest}")))?;
    Ok(format!("blobs/sha256/{hex}"))
}

fn append_tar_bytes<W: std::io::Write>(
    builder: &mut tar::Builder<W>,
    path: &str,
    data: &[u8],
) -> std::io::Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(data.len() as u64);
    header.set_mode(0o644);
    header.set_mtime(0);
    header.set_uid(0);
    header.set_gid(0);
    header.set_cksum();
    builder.append_data(&mut header, path, data)?;
    Ok(())
}

async fn runtime_load(runner: &ContainerRunner, archive: &Path) -> Result<(), RunnerError> {
    let mut cmd = Command::new(&runner.binary);
    cmd.arg("load").arg("-i").arg(archive);
    let output = run_to_completion(cmd, &format!("{} load", runner.name())).await?;
    if !output.status.success() {
        return Err(non_zero(&format!("{} load", runner.name()), output));
    }
    Ok(())
}

// ── Public entry points ─────────────────────────────────────────────────────

/// Execute one RUN against a base image already known to the runtime.
///
/// `base_image` is whatever string the runtime accepts in `FROM` — a tag, a
/// digest reference, or an image ID. The function:
///
/// 1. Looks up the runtime's image ID for `base_image` (so the cache key is
///    content-addressed, not tag-keyed).
/// 2. Returns the cached layer if `cache_dir` is `Some` and a cache hit is
///    found.
/// 3. Otherwise writes a temporary `FROM <base>\nRUN <command>` Dockerfile,
///    builds it, exports the result as an OCI archive, and returns the new
///    top layer as a [`LayerSource`].
pub async fn run_step_runtime(
    runner: &ContainerRunner,
    base_image: &str,
    command: &RunCommand,
    state: &RunState,
    cache_dir: Option<&Path>,
) -> Result<LayerSource, RunnerError> {
    let base_id = inspect_image_id(runner, base_image).await?;
    let cache_key = compute_cache_key(&base_id, command, state);

    if let Some(dir) = cache_dir
        && let Some(cached) = read_layer_cache(dir, &cache_key)?
    {
        return Ok(cached);
    }

    let scratch = TempDir::new()?;
    let dockerfile_path = scratch.path().join("Dockerfile");
    write_dockerfile(&dockerfile_path, base_image, command, state)?;

    let new_tag = format!("umf-run:{}", &cache_key[..16]);
    runtime_build(runner, scratch.path(), &new_tag).await?;

    let out_archive = scratch.path().join("out.oci.tar");
    runtime_save_oci(runner, &new_tag, &out_archive).await?;

    let layer = extract_top_layer(&out_archive)?;

    if let Some(dir) = cache_dir {
        write_layer_cache(dir, &cache_key, &layer)?;
    }

    // Best-effort cleanup; ignore failures.
    let _ = runtime_rmi(runner, &new_tag).await;

    Ok(layer)
}

/// Convenience: load `base_ref` from `layout` into the runtime, then run a
/// step against it. Cache directory defaults to `<layout>/.umf-cache/runs/`.
pub async fn run_step_layout(
    runner: &ContainerRunner,
    layout: &ImageLayout,
    base_ref: &str,
    command: &RunCommand,
    state: &RunState,
) -> Result<LayerSource, RunnerError> {
    let runtime_tag = load_image_from_layout(runner, layout, base_ref).await?;
    let cache_dir = layout.root().join(".umf-cache").join("runs");
    fs::create_dir_all(&cache_dir)?;
    run_step_runtime(runner, &runtime_tag, command, state, Some(&cache_dir)).await
}

// ── Dockerfile + runtime build/save plumbing ────────────────────────────────

fn write_dockerfile(
    path: &Path,
    base_image: &str,
    command: &RunCommand,
    state: &RunState,
) -> Result<(), RunnerError> {
    let mut buf = String::new();
    buf.push_str(&format!("FROM {base_image}\n"));

    if let Some(shell) = state.shell.as_ref() {
        buf.push_str("SHELL ");
        buf.push_str(&serde_json::to_string(shell)?);
        buf.push('\n');
    }
    if let Some(user) = state.user.as_ref() {
        buf.push_str(&format!("USER {user}\n"));
    }
    if let Some(wd) = state.working_dir.as_ref() {
        buf.push_str(&format!("WORKDIR {wd}\n"));
    }
    // Per-RUN env: emit ENV directives so the resulting layer's config carries
    // them; this matches Docker's accumulation semantics across RUNs.
    for (k, v) in &state.env {
        buf.push_str(&format!("ENV {k}={}\n", shell_quote(v)));
    }

    match command {
        RunCommand::Shell(s) => buf.push_str(&format!("RUN {s}\n")),
        RunCommand::Exec(argv) => {
            let json = serde_json::to_string(argv)?;
            buf.push_str(&format!("RUN {json}\n"));
        }
    }

    let mut f = File::create(path)?;
    f.write_all(buf.as_bytes())?;
    f.flush()?;
    Ok(())
}

fn shell_quote(value: &str) -> String {
    // Double-quote and escape backslashes / double-quotes. Good enough for
    // Dockerfile ENV values; not a security boundary (the caller controls the
    // value).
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

async fn runtime_build(
    runner: &ContainerRunner,
    context_dir: &Path,
    output_tag: &str,
) -> Result<(), RunnerError> {
    let mut cmd = Command::new(&runner.binary);
    cmd.arg("build")
        .args(["--no-cache", "-t", output_tag, "-f", "Dockerfile"])
        .arg(".")
        .current_dir(context_dir);
    let output = run_to_completion(cmd, &format!("{} build", runner.name())).await?;
    if !output.status.success() {
        return Err(non_zero(&format!("{} build", runner.name()), output));
    }
    Ok(())
}

async fn runtime_save_oci(
    runner: &ContainerRunner,
    image: &str,
    output: &Path,
) -> Result<(), RunnerError> {
    // Try OCI archive first; if the runtime doesn't support --format
    // oci-archive (older docker), fall back to docker-archive. Our
    // extract_top_layer handles both formats.
    let mut cmd = Command::new(&runner.binary);
    cmd.args(["save"]).arg("-o").arg(output).arg(image);
    let output_res = run_to_completion(cmd, &format!("{} save", runner.name())).await?;
    if !output_res.status.success() {
        return Err(non_zero(&format!("{} save", runner.name()), output_res));
    }
    Ok(())
}

async fn runtime_rmi(runner: &ContainerRunner, tag: &str) -> Result<(), RunnerError> {
    let mut cmd = Command::new(&runner.binary);
    cmd.args(["rmi", "-f", tag]);
    let _ = run_to_completion(cmd, &format!("{} rmi", runner.name())).await?;
    Ok(())
}

async fn inspect_image_id(runner: &ContainerRunner, image: &str) -> Result<String, RunnerError> {
    let mut cmd = Command::new(&runner.binary);
    cmd.args(["image", "inspect", "--format", "{{.Id}}", image]);
    let output = run_to_completion(cmd, &format!("{} image inspect", runner.name())).await?;
    if !output.status.success() {
        return Err(non_zero(
            &format!("{} image inspect {image}", runner.name()),
            output,
        ));
    }
    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id.is_empty() {
        return Err(RunnerError::UnparsableOutput(format!(
            "empty ID for image {image}"
        )));
    }
    Ok(id)
}

async fn run_to_completion(
    mut cmd: Command,
    label: &str,
) -> Result<std::process::Output, RunnerError> {
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.output().await.map_err(|err| RunnerError::Spawn {
        bin: label.to_string(),
        err,
    })
}

fn non_zero(summary: &str, output: std::process::Output) -> RunnerError {
    RunnerError::NonZeroExit {
        summary: summary.to_string(),
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

// ── Top-layer extraction ────────────────────────────────────────────────────

/// Read the result archive and return the layer the RUN added — the last
/// entry in the image config's `rootfs.diff_ids` and the corresponding
/// compressed layer blob.
///
/// Supports both OCI archive format (`oci-layout` + `index.json` at root) and
/// the legacy docker-archive format (`manifest.json` at root). Either way
/// the top layer is identified through the OCI image config.
fn extract_top_layer(archive_path: &Path) -> Result<LayerSource, RunnerError> {
    let bytes = fs::read(archive_path)?;
    let members = read_tar_members(&bytes)?;

    if let Some(_oci) = members.get("oci-layout") {
        extract_top_layer_oci(&members)
    } else if members.contains_key("manifest.json") {
        extract_top_layer_docker(&members)
    } else {
        Err(RunnerError::MalformedArchive(
            "neither oci-layout nor manifest.json found at archive root".into(),
        ))
    }
}

fn read_tar_members(bytes: &[u8]) -> Result<BTreeMap<String, Vec<u8>>, RunnerError> {
    let mut out = BTreeMap::new();
    let mut archive = tar::Archive::new(bytes);
    for entry in archive.entries()? {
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

fn extract_top_layer_oci(members: &BTreeMap<String, Vec<u8>>) -> Result<LayerSource, RunnerError> {
    let index_bytes = members
        .get("index.json")
        .ok_or_else(|| RunnerError::MalformedArchive("missing index.json".into()))?;
    let index: OciImageIndex = serde_json::from_slice(index_bytes)?;
    let entry = index
        .manifests
        .first()
        .ok_or_else(|| RunnerError::MalformedArchive("index.json has no entries".into()))?;
    let manifest_bytes = lookup_blob(members, &entry.digest)?;
    let manifest: OciImageManifest = serde_json::from_slice(manifest_bytes)?;
    let config_bytes = lookup_blob(members, &manifest.config.digest)?;
    let diff_ids = extract_diff_ids(config_bytes)?;
    let last_layer = manifest
        .layers
        .last()
        .ok_or_else(|| RunnerError::MalformedArchive("manifest has no layers".into()))?;
    let last_diff_id = diff_ids
        .last()
        .ok_or_else(|| RunnerError::MalformedArchive("config has no rootfs.diff_ids".into()))?
        .clone();
    let blob = lookup_blob(members, &last_layer.digest)?;
    Ok(LayerSource {
        data: Bytes::from(blob.clone()),
        media_type: layer_media_type(&last_layer.media_type),
        diff_id: last_diff_id,
    })
}

fn extract_top_layer_docker(
    members: &BTreeMap<String, Vec<u8>>,
) -> Result<LayerSource, RunnerError> {
    // docker-archive manifest.json: array of { Config, Layers, RepoTags, ... }.
    #[derive(serde::Deserialize)]
    struct DockerManifestEntry {
        #[serde(rename = "Config")]
        config: String,
        #[serde(rename = "Layers")]
        layers: Vec<String>,
    }

    let manifest_bytes = members
        .get("manifest.json")
        .ok_or_else(|| RunnerError::MalformedArchive("missing manifest.json".into()))?;
    let entries: Vec<DockerManifestEntry> = serde_json::from_slice(manifest_bytes)?;
    let entry = entries
        .first()
        .ok_or_else(|| RunnerError::MalformedArchive("manifest.json is empty".into()))?;

    let config_bytes = members.get(&entry.config).ok_or_else(|| {
        RunnerError::MalformedArchive(format!("config {} not in archive", entry.config))
    })?;
    let diff_ids = extract_diff_ids(config_bytes)?;
    let top_layer_path = entry
        .layers
        .last()
        .ok_or_else(|| RunnerError::MalformedArchive("entry has no layers".into()))?;
    let top_diff_id = diff_ids
        .last()
        .cloned()
        .ok_or_else(|| RunnerError::MalformedArchive("config has no rootfs.diff_ids".into()))?;
    let blob = members.get(top_layer_path).ok_or_else(|| {
        RunnerError::MalformedArchive(format!("layer {top_layer_path} not in archive"))
    })?;
    // docker save's per-layer "layer.tar" entries are uncompressed. We need
    // the gzipped form for our LayerSource so it lands in the layout as a
    // valid OCI layer blob.
    let gz = gzip_bytes(blob)?;
    Ok(LayerSource {
        data: Bytes::from(gz),
        media_type: IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string(),
        diff_id: top_diff_id,
    })
}

fn lookup_blob<'a>(
    members: &'a BTreeMap<String, Vec<u8>>,
    digest: &str,
) -> Result<&'a Vec<u8>, RunnerError> {
    let key = blob_member_path(digest)?;
    members
        .get(&key)
        .ok_or_else(|| RunnerError::MalformedArchive(format!("blob {digest} not in archive")))
}

fn extract_diff_ids(config_bytes: &[u8]) -> Result<Vec<String>, RunnerError> {
    #[derive(serde::Deserialize)]
    struct Doc {
        rootfs: Rootfs,
    }
    #[derive(serde::Deserialize)]
    struct Rootfs {
        diff_ids: Vec<String>,
    }
    let doc: Doc = serde_json::from_slice(config_bytes)?;
    Ok(doc.rootfs.diff_ids)
}

fn layer_media_type(declared: &str) -> String {
    // Normalise; an empty mediaType (docker-archive case) maps to the OCI
    // gzipped-layer media type.
    if declared.is_empty() {
        IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string()
    } else if declared == IMAGE_MANIFEST_MEDIA_TYPE {
        // Unlikely on a layer descriptor, but fall back safely.
        IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string()
    } else if declared == IMAGE_LAYER_MEDIA_TYPE {
        // Uncompressed: caller should be aware. We still surface verbatim.
        declared.to_string()
    } else {
        declared.to_string()
    }
}

fn gzip_bytes(input: &[u8]) -> std::io::Result<Vec<u8>> {
    use flate2::Compression;
    use flate2::write::GzEncoder;
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut encoder = GzEncoder::new(&mut out, Compression::default());
    encoder.write_all(input)?;
    encoder.finish()?;
    Ok(out)
}

// ── Cache ───────────────────────────────────────────────────────────────────

fn compute_cache_key(base_id: &str, command: &RunCommand, state: &RunState) -> String {
    let mut hasher = Sha256::new();
    hasher.update(base_id.as_bytes());
    hasher.update([0u8]);
    hasher.update(command.cache_key_str().as_bytes());
    hasher.update([0u8]);
    if let Some(user) = &state.user {
        hasher.update(b"u:");
        hasher.update(user.as_bytes());
        hasher.update([0u8]);
    }
    if let Some(wd) = &state.working_dir {
        hasher.update(b"w:");
        hasher.update(wd.as_bytes());
        hasher.update([0u8]);
    }
    if let Some(shell) = &state.shell {
        hasher.update(b"s:");
        hasher.update(shell.join("\u{0}").as_bytes());
        hasher.update([0u8]);
    }
    for (k, v) in &state.env {
        hasher.update(b"e:");
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update([0u8]);
    }
    hex::encode(hasher.finalize())
}

fn read_layer_cache(dir: &Path, key: &str) -> Result<Option<LayerSource>, RunnerError> {
    let entry = dir.join(key);
    let layer_path = entry.join("layer");
    let meta_path = entry.join("meta.json");
    if !layer_path.is_file() || !meta_path.is_file() {
        return Ok(None);
    }
    let data = fs::read(&layer_path)?;
    let meta: CacheMeta = serde_json::from_slice(&fs::read(&meta_path)?)?;
    Ok(Some(LayerSource {
        data: Bytes::from(data),
        media_type: meta.media_type,
        diff_id: meta.diff_id,
    }))
}

fn write_layer_cache(dir: &Path, key: &str, layer: &LayerSource) -> Result<(), RunnerError> {
    let entry = dir.join(key);
    fs::create_dir_all(&entry)?;
    fs::write(entry.join("layer"), &layer.data)?;
    let meta = CacheMeta {
        media_type: layer.media_type.clone(),
        diff_id: layer.diff_id.clone(),
    };
    fs::write(entry.join("meta.json"), serde_json::to_vec(&meta)?)?;
    Ok(())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CacheMeta {
    media_type: String,
    diff_id: String,
}

fn short_digest(digest: &str) -> String {
    digest
        .strip_prefix("sha256:")
        .map(|s| s[..s.len().min(12)].to_string())
        .unwrap_or_else(|| "unknown".to_string())
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn shell_form_cache_key_includes_command() {
        let state = RunState::default();
        let a = compute_cache_key("sha256:aaaa", &RunCommand::Shell("echo a".into()), &state);
        let b = compute_cache_key("sha256:aaaa", &RunCommand::Shell("echo b".into()), &state);
        assert_ne!(a, b);
    }

    #[test]
    fn cache_key_distinguishes_shell_and_exec() {
        let state = RunState::default();
        let shell = compute_cache_key("sha256:aaaa", &RunCommand::Shell("echo a".into()), &state);
        let exec = compute_cache_key(
            "sha256:aaaa",
            &RunCommand::Exec(vec!["echo".into(), "a".into()]),
            &state,
        );
        assert_ne!(shell, exec);
    }

    #[test]
    fn cache_key_includes_env() {
        let mut state = RunState::default();
        let a = compute_cache_key("sha256:aaaa", &RunCommand::Shell("x".into()), &state);
        state.env.insert("FOO".into(), "1".into());
        let b = compute_cache_key("sha256:aaaa", &RunCommand::Shell("x".into()), &state);
        assert_ne!(a, b);
    }

    #[test]
    fn cache_round_trip() {
        let dir = tempdir().expect("tempdir");
        let layer = LayerSource {
            data: Bytes::from_static(b"hello"),
            media_type: IMAGE_LAYER_GZIP_MEDIA_TYPE.to_string(),
            diff_id: "sha256:1234".to_string(),
        };
        write_layer_cache(dir.path(), "abc123", &layer).expect("write");
        let read = read_layer_cache(dir.path(), "abc123")
            .expect("read")
            .expect("hit");
        assert_eq!(read.data, layer.data);
        assert_eq!(read.diff_id, layer.diff_id);
        assert_eq!(read.media_type, layer.media_type);
    }

    #[test]
    fn cache_miss_returns_none() {
        let dir = tempdir().expect("tempdir");
        let read = read_layer_cache(dir.path(), "absent").expect("read");
        assert!(read.is_none());
    }

    #[test]
    fn shell_quote_handles_specials() {
        assert_eq!(shell_quote("plain"), "\"plain\"");
        assert_eq!(shell_quote("a \"b\" c"), "\"a \\\"b\\\" c\"");
        assert_eq!(shell_quote("back\\slash"), "\"back\\\\slash\"");
    }

    #[test]
    fn blob_member_path_rejects_non_sha256() {
        assert!(blob_member_path("md5:abc").is_err());
        assert!(blob_member_path("sha256:abc").is_ok());
    }
}
