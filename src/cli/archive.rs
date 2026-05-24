//! `umf save / load` — round-trip refs between the local OCI layout
//! and an OCI Image Layout tarball (compatible with `skopeo copy
//! oci-archive:` and `docker save`).

use std::path::Path;

use thiserror::Error;
use umf_oci::registry::ImageLayout;

use crate::cli::util;

#[derive(Debug, Error)]
pub(crate) enum CliArchiveError {
    #[error("layout dir: {0}")]
    LayoutDir(String),
    #[error("archive: {0}")]
    Archive(#[from] umf_oci::archive::ArchiveError),
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// `umf save` — write `references` from the layout to an OCI Image
/// Layout tarball (`-` for stdout).
pub(crate) fn run_save(
    references: &[String],
    output: &Path,
    layout_dir: Option<&Path>,
) -> Result<(), CliArchiveError> {
    let layout_dir = match layout_dir {
        Some(p) => p.to_path_buf(),
        None => util::default_layout_dir().map_err(CliArchiveError::LayoutDir)?,
    };
    let layout = ImageLayout::init(&layout_dir)
        .map_err(|e| CliArchiveError::Archive(umf_oci::archive::ArchiveError::Registry(e)))?;

    if output == Path::new("-") {
        let stdout = std::io::stdout();
        let handle = stdout.lock();
        umf_oci::archive::save_to_writer(&layout, references, handle)?;
    } else {
        let file = std::fs::File::create(output)?;
        let buffered = std::io::BufWriter::new(file);
        umf_oci::archive::save_to_writer(&layout, references, buffered)?;
    }
    eprintln!(
        "Saved {} ref(s) to {}",
        references.len(),
        if output == Path::new("-") {
            "<stdout>".to_string()
        } else {
            output.display().to_string()
        },
    );
    Ok(())
}

/// `umf load` — merge an OCI Image Layout tarball (`-` for stdin) into
/// the local layout, optionally overwriting colliding refs.
pub(crate) fn run_load(
    input: &Path,
    overwrite: bool,
    layout_dir: Option<&Path>,
) -> Result<(), CliArchiveError> {
    let layout_dir = match layout_dir {
        Some(p) => p.to_path_buf(),
        None => util::default_layout_dir().map_err(CliArchiveError::LayoutDir)?,
    };
    let layout = ImageLayout::init(&layout_dir)
        .map_err(|e| CliArchiveError::Archive(umf_oci::archive::ArchiveError::Registry(e)))?;

    let loaded = if input == Path::new("-") {
        let stdin = std::io::stdin();
        let handle = stdin.lock();
        umf_oci::archive::load_from_reader(&layout, handle, overwrite)?
    } else {
        let file = std::fs::File::open(input)?;
        let buffered = std::io::BufReader::new(file);
        umf_oci::archive::load_from_reader(&layout, buffered, overwrite)?
    };

    if loaded.is_empty() {
        eprintln!("(archive carried no tagged refs to merge)");
    } else {
        eprintln!("Loaded {} ref(s):", loaded.len());
        for r in &loaded {
            eprintln!("  {r}");
        }
    }
    Ok(())
}
