//! `umf inspect` — resolve an OCI artifact (pulling on miss) and report
//! its UMF labels, target type, runtime config, layer composition, and
//! history as either a table or structured JSON.

use std::path::Path;

use oci_client::Reference;
use thiserror::Error;
use tracing::info;
use umf_oci::registry::auth::resolve_auth_for;
use umf_oci::registry::{ImageLayout, RegistryError};

use crate::cli::InspectFormat;
use crate::cli::util::{self, CredentialError};

#[derive(Debug, Error)]
pub(crate) enum CliInspectError {
    #[error("layout dir: {0}")]
    LayoutDir(String),
    #[error("read password from stdin: {0}")]
    PasswordStdin(std::io::Error),
    #[error("--password-stdin requires --username")]
    PasswordStdinWithoutUsername,
    #[error("invalid OCI reference {reference:?}: {err}")]
    BadReference {
        reference: String,
        err: oci_client::ParseError,
    },
    #[error("registry: {0}")]
    Registry(#[from] RegistryError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("manifest / config JSON: {0}")]
    Json(#[from] serde_json::Error),
}

impl From<CredentialError> for CliInspectError {
    fn from(err: CredentialError) -> Self {
        match err {
            CredentialError::PasswordStdinWithoutUsername => Self::PasswordStdinWithoutUsername,
            CredentialError::PasswordStdin(e) => Self::PasswordStdin(e),
        }
    }
}

/// Bundled `umf inspect` flags.
pub(crate) struct InspectArgs<'a> {
    pub(crate) reference: &'a str,
    pub(crate) format: InspectFormat,
    pub(crate) show_blobs: bool,
    pub(crate) layout_dir_override: Option<&'a Path>,
    pub(crate) insecure_registry: bool,
    pub(crate) username: Option<&'a str>,
    pub(crate) password_stdin: bool,
}

/// Resolve the image (pulling on miss), build the report, and render
/// it as a table or JSON.
pub(crate) fn run_inspect(args: InspectArgs<'_>) -> Result<(), CliInspectError> {
    let layout_dir = match args.layout_dir_override {
        Some(p) => p.to_path_buf(),
        None => util::default_layout_dir().map_err(CliInspectError::LayoutDir)?,
    };
    let layout = ImageLayout::init(&layout_dir)?;
    info!(layout = %layout_dir.display(), "layout ready");

    let reference: Reference = args
        .reference
        .parse()
        .map_err(
            |err: oci_client::ParseError| CliInspectError::BadReference {
                reference: args.reference.to_string(),
                err,
            },
        )?;

    // Pull-on-miss using the same chain `umf run` / `umf build --push` use.
    if umf_builder::introspect::introspect(&layout, args.reference).is_err() {
        info!(reference = %reference, "image not in layout; pulling");
        let credentials = util::credential_override(args.username, args.password_stdin)?;
        let auth = resolve_auth_for(Some(reference.registry()), &credentials);
        let client = util::registry_client_for(&reference, args.insecure_registry);
        let rt = tokio::runtime::Runtime::new()?;
        rt.block_on(client.pull(&reference, &auth, &layout))?;
    }

    let report = build_inspect_report(&layout, args.reference)?;
    match args.format {
        InspectFormat::Table => render_inspect_table(&report, args.show_blobs),
        InspectFormat::Json => {
            let json = serde_json::to_string_pretty(&report)?;
            println!("{json}");
        }
    }
    Ok(())
}

/// Structured inspect report — what we serialise to JSON and use to
/// drive the table renderer. Lives in the CLI (rather than in a
/// library crate) because it's a CLI-shaped view of an OCI image
/// composed from `umf-builder::introspect` + raw manifest + raw
/// image-config reads. Other callers wouldn't reach for this shape.
#[derive(Debug, serde::Serialize)]
struct InspectReport {
    reference: String,
    manifest: ManifestSummary,
    target: TargetSummary,
    image: ImageMetadata,
    runtime: RuntimeConfig,
    layers: Vec<LayerSummary>,
    history: Vec<HistoryEntry>,
    labels: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, serde::Serialize)]
struct ManifestSummary {
    digest: String,
    schema_version: u8,
    media_type: Option<String>,
    config_digest: String,
    layer_count: usize,
}

#[derive(Debug, serde::Serialize)]
struct TargetSummary {
    kind: String,
    provenance: String,
    spec_version: Option<String>,
}

#[derive(Debug, Default, serde::Serialize)]
struct ImageMetadata {
    architecture: Option<String>,
    os: Option<String>,
    created: Option<String>,
    author: Option<String>,
}

#[derive(Debug, Default, serde::Serialize)]
struct RuntimeConfig {
    entrypoint: Vec<String>,
    cmd: Vec<String>,
    env: Vec<String>,
    working_dir: Option<String>,
    user: Option<String>,
    exposed_ports: Vec<String>,
    volumes: Vec<String>,
    stop_signal: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct LayerSummary {
    index: usize,
    digest: String,
    media_type: String,
    size_bytes: i64,
    diff_id: Option<String>,
}

#[derive(Debug, serde::Serialize)]
struct HistoryEntry {
    created: Option<String>,
    created_by: Option<String>,
    author: Option<String>,
    comment: Option<String>,
    empty_layer: bool,
}

fn build_inspect_report(
    layout: &ImageLayout,
    ref_name: &str,
) -> Result<InspectReport, CliInspectError> {
    use oci_client::manifest::OciManifest;

    let profile = umf_builder::introspect::introspect(layout, ref_name)?;

    // Resolve manifest bytes; for image-index entries, pick the linux/amd64
    // child manifest the same way `umf-engine::bundle::Bundle::from_image`
    // does. Inspect doesn't unpack layers so this stays cheap.
    let entry = layout
        .lookup_ref(ref_name)?
        .ok_or_else(|| RegistryError::NotFound(ref_name.to_string()))?;
    let top_bytes = layout.read_blob(&entry.digest)?;
    let parsed: OciManifest = serde_json::from_slice(&top_bytes)?;
    let (manifest_digest, manifest_bytes) = match parsed {
        OciManifest::Image(_) => (entry.digest.clone(), top_bytes),
        OciManifest::ImageIndex(index) => {
            use oci_spec::image::{Arch, Os};
            let chosen = index
                .manifests
                .iter()
                .find(|m| {
                    m.platform.as_ref().is_some_and(|p| {
                        p.os == Os::Linux
                            && p.architecture == Arch::Amd64
                            && p.variant.as_deref().is_none_or(str::is_empty)
                    })
                })
                .or_else(|| index.manifests.first())
                .ok_or_else(|| {
                    RegistryError::InvalidLayout("image index has no manifests".into())
                })?;
            let child = layout.read_blob(&chosen.digest)?;
            (chosen.digest.clone(), child)
        }
    };
    let manifest: oci_client::manifest::OciImageManifest = serde_json::from_slice(&manifest_bytes)?;
    let config_bytes = layout.read_blob(&manifest.config.digest)?;
    let config: InspectImageConfig = serde_json::from_slice(&config_bytes).unwrap_or_default();

    let layers = manifest
        .layers
        .iter()
        .enumerate()
        .map(|(i, l)| LayerSummary {
            index: i,
            digest: l.digest.clone(),
            media_type: l.media_type.clone(),
            size_bytes: l.size,
            diff_id: config.rootfs.diff_ids.get(i).cloned(),
        })
        .collect();

    let history = config
        .history
        .iter()
        .map(|h| HistoryEntry {
            created: h.created.clone(),
            created_by: h.created_by.clone(),
            author: h.author.clone(),
            comment: h.comment.clone(),
            empty_layer: h.empty_layer.unwrap_or(false),
        })
        .collect();

    let spec_version = profile.labels.get(umf_core::label::SPEC_VERSION).cloned();

    let report = InspectReport {
        reference: ref_name.to_string(),
        manifest: ManifestSummary {
            digest: manifest_digest,
            schema_version: manifest.schema_version,
            media_type: manifest.media_type.clone(),
            config_digest: manifest.config.digest.clone(),
            layer_count: manifest.layers.len(),
        },
        target: TargetSummary {
            kind: format!("{:?}", profile.kind),
            provenance: format!("{:?}", profile.source),
            spec_version,
        },
        image: ImageMetadata {
            architecture: config.architecture.clone(),
            os: config.os.clone(),
            created: config.created.clone(),
            author: config.author.clone(),
        },
        runtime: RuntimeConfig {
            entrypoint: config.config.entrypoint.clone(),
            cmd: config.config.cmd.clone(),
            env: config.config.env.clone(),
            working_dir: nonempty(&config.config.working_dir),
            user: nonempty(&config.config.user),
            exposed_ports: config.config.exposed_ports.keys().cloned().collect(),
            volumes: config.config.volumes.keys().cloned().collect(),
            stop_signal: config.config.stop_signal.clone(),
        },
        layers,
        history,
        labels: profile.labels.clone(),
    };
    Ok(report)
}

fn nonempty(s: &str) -> Option<String> {
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// Local mirror of the OCI image-config JSON shape — richer than what
/// `umf-engine::bundle` reads (we need user / exposed-ports / volumes /
/// stop-signal / history / labels for the inspect view).
#[derive(Debug, Default, serde::Deserialize)]
struct InspectImageConfig {
    #[serde(default)]
    architecture: Option<String>,
    #[serde(default)]
    os: Option<String>,
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    config: InspectContainerConfig,
    #[serde(default)]
    rootfs: InspectRootfs,
    #[serde(default)]
    history: Vec<InspectHistoryEntry>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct InspectContainerConfig {
    #[serde(default, rename = "User")]
    user: String,
    #[serde(default, rename = "Env")]
    env: Vec<String>,
    #[serde(default, rename = "Entrypoint")]
    entrypoint: Vec<String>,
    #[serde(default, rename = "Cmd")]
    cmd: Vec<String>,
    #[serde(default, rename = "WorkingDir")]
    working_dir: String,
    #[serde(default, rename = "ExposedPorts")]
    exposed_ports: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default, rename = "Volumes")]
    volumes: std::collections::BTreeMap<String, serde_json::Value>,
    #[serde(default, rename = "StopSignal")]
    stop_signal: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct InspectRootfs {
    #[serde(default)]
    diff_ids: Vec<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
struct InspectHistoryEntry {
    #[serde(default)]
    created: Option<String>,
    #[serde(default)]
    created_by: Option<String>,
    #[serde(default)]
    author: Option<String>,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    empty_layer: Option<bool>,
}

fn render_inspect_table(r: &InspectReport, show_blobs: bool) {
    println!("Reference: {}", r.reference);
    println!("Manifest:  {}", r.manifest.digest);
    println!(
        "Schema:    v{} ({})",
        r.manifest.schema_version,
        r.manifest.media_type.as_deref().unwrap_or("unknown"),
    );
    println!();
    println!(
        "Target type:  {} (from {})",
        r.target.kind, r.target.provenance
    );
    if let Some(spec) = &r.target.spec_version {
        println!("Spec version: {spec}");
    }
    println!();
    println!(
        "Architecture: {}",
        r.image.architecture.as_deref().unwrap_or("(unknown)"),
    );
    println!(
        "OS:           {}",
        r.image.os.as_deref().unwrap_or("(unknown)")
    );
    println!(
        "Created:      {}",
        r.image.created.as_deref().unwrap_or("(unset)")
    );
    println!(
        "Author:       {}",
        r.image.author.as_deref().unwrap_or("(unset)")
    );
    println!();
    println!("Runtime config:");
    println!(
        "  ENTRYPOINT  {}",
        if r.runtime.entrypoint.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.entrypoint.join(" ")
        },
    );
    println!(
        "  CMD         {}",
        if r.runtime.cmd.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.cmd.join(" ")
        },
    );
    if r.runtime.env.is_empty() {
        println!("  ENV         (none)");
    } else {
        println!("  ENV         {}", r.runtime.env[0]);
        for entry in &r.runtime.env[1..] {
            println!("              {entry}");
        }
    }
    println!(
        "  WORKDIR     {}",
        r.runtime.working_dir.as_deref().unwrap_or("(default)"),
    );
    println!(
        "  USER        {}",
        r.runtime.user.as_deref().unwrap_or("(default)")
    );
    println!(
        "  EXPOSE      {}",
        if r.runtime.exposed_ports.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.exposed_ports.join(", ")
        },
    );
    println!(
        "  VOLUME      {}",
        if r.runtime.volumes.is_empty() {
            "(none)".to_string()
        } else {
            r.runtime.volumes.join(", ")
        },
    );
    println!(
        "  STOPSIGNAL  {}",
        r.runtime.stop_signal.as_deref().unwrap_or("(default)"),
    );
    println!();
    println!("Layers ({}):", r.layers.len());
    for layer in &r.layers {
        if show_blobs {
            println!(
                "  [{:>2}] {} ({}B {})  diff: {}",
                layer.index,
                layer.digest,
                util::human_size(layer.size_bytes),
                short_media(&layer.media_type),
                layer.diff_id.as_deref().unwrap_or("(unknown)"),
            );
        } else {
            println!(
                "  [{:>2}] {}  {}B {}",
                layer.index,
                &layer.digest[..layer.digest.len().min(19)],
                util::human_size(layer.size_bytes),
                short_media(&layer.media_type),
            );
        }
    }
    println!();
    if !r.history.is_empty() {
        println!("History ({}):", r.history.len());
        for (i, h) in r.history.iter().enumerate() {
            let marker = if h.empty_layer { "·" } else { "✓" };
            println!(
                "  [{:>2}] {} {} {}",
                i,
                marker,
                h.created.as_deref().unwrap_or("(no time)"),
                h.created_by.as_deref().unwrap_or("(no command)"),
            );
        }
        println!();
    }
    println!("Labels ({}):", r.labels.len());
    let mut umf_labels: Vec<_> = r
        .labels
        .iter()
        .filter(|(k, _)| k.starts_with("org.imagilux.umf."))
        .collect();
    let mut other_labels: Vec<_> = r
        .labels
        .iter()
        .filter(|(k, _)| !k.starts_with("org.imagilux.umf."))
        .collect();
    umf_labels.sort_by(|a, b| a.0.cmp(b.0));
    other_labels.sort_by(|a, b| a.0.cmp(b.0));
    for (k, v) in umf_labels.iter().chain(other_labels.iter()) {
        println!("  {k} = {v}");
    }
}

fn short_media(m: &str) -> &str {
    // Trim the noisy `application/vnd.oci.image.layer.v1.tar+gzip`
    // shape to just the last segment for the compact view.
    m.rsplit('.').next().unwrap_or(m)
}
