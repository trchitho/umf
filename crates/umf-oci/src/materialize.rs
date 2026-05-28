//! Materialize an OCI image's layers into a rootfs directory.
//!
//! Applies layer tarballs in manifest order to a target directory, honouring
//! OCI whiteouts (`.wh.<name>` deletions and `.wh..wh..opq` opaque-directory
//! markers) so the result is the merged filesystem view. Where
//! [`crate::staging::BuildStaging`] accumulates an in-progress build tree, this
//! is the read side: it turns a *finished* image into a concrete rootfs that
//! the projector (`umf compile`) writes onto a disk's root partition.
//!
//! Lean by design — depends only on the layout's blob store, never on the
//! container engine. The boreal deploy path and `umf compile` both rely on
//! this staying engine-free.

use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use thiserror::Error;
use tracing::debug;

use crate::registry::ImageLayout;
use crate::registry::error::RegistryError;

/// OCI whiteout prefix: `.wh.<name>` deletes `<name>` from the lower layers.
const WH_PREFIX: &str = ".wh.";
/// OCI opaque marker: `.wh..wh..opq` clears the containing directory's
/// lower-layer contents before this layer's entries apply.
const WH_OPAQUE: &str = ".wh..wh..opq";

/// Errors produced while materializing layers into a rootfs.
#[derive(Debug, Error)]
pub enum MaterializeError {
    /// Resolving a layer blob in the layout failed.
    #[error("resolving layer blob: {0}")]
    Layout(#[from] RegistryError),

    /// Applying a specific layer failed.
    #[error("applying layer {digest}: {source}")]
    Layer {
        /// Digest of the layer that failed.
        digest: String,
        /// Underlying I/O error.
        #[source]
        source: io::Error,
    },

    /// I/O error creating the target or opening a blob.
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
}

/// Apply each layer of `layer_digests` (in order) onto `target`, producing the
/// merged rootfs. Each digest names a (possibly gzipped) tar blob in `layout`.
/// Whiteouts are honoured, so deletions in upper layers remove files
/// contributed by lower ones.
pub fn materialize_layers<S: AsRef<str>>(
    layout: &ImageLayout,
    layer_digests: &[S],
    target: &Path,
) -> Result<(), MaterializeError> {
    fs::create_dir_all(target)?;
    for d in layer_digests {
        let digest = d.as_ref();
        let path = layout.blob_path(digest)?;
        let file = fs::File::open(&path)?;
        apply_layer(file, target).map_err(|source| MaterializeError::Layer {
            digest: digest.to_string(),
            source,
        })?;
        debug!(layer = %digest, "applied layer to rootfs");
    }
    Ok(())
}

/// Apply a single (possibly gzipped) layer tar stream onto `target`, processing
/// OCI whiteouts. Public for callers that already hold the layer bytes (and for
/// targeted tests); [`materialize_layers`] is the usual entry point.
pub fn apply_layer<R: Read>(source: R, target: &Path) -> io::Result<()> {
    // Peek two bytes to detect gzip, then chain them back ahead of the rest —
    // same trick as `staging`, but kept local so this module stays self-contained.
    let mut reader = io::BufReader::new(source);
    let mut peek = [0u8; 2];
    let n = read_full(&mut reader, &mut peek)?;
    let combined = (&peek[..n]).chain(reader);
    if n == 2 && peek == [0x1f, 0x8b] {
        apply_tar(GzDecoder::new(combined), target)
    } else {
        apply_tar(combined, target)
    }
}

fn apply_tar<R: Read>(source: R, target: &Path) -> io::Result<()> {
    let mut archive = tar::Archive::new(source);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(true);

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        match classify(&path) {
            Whiteout::Opaque(dir) => clear_dir(&safe_join(target, &dir)?)?,
            Whiteout::Remove(victim) => remove_path(&safe_join(target, &victim)?)?,
            Whiteout::None => {
                // `unpack_in` returns false when it refuses an unsafe path
                // (absolute / traversal); we let it skip those silently.
                entry.unpack_in(target)?;
            }
        }
    }
    Ok(())
}

/// Whiteout classification of a layer entry by its path.
enum Whiteout {
    /// `.wh..wh..opq` in a directory — clear that directory's existing contents.
    Opaque(PathBuf),
    /// `.wh.<name>` — remove `<dir>/<name>`.
    Remove(PathBuf),
    /// An ordinary entry.
    None,
}

fn classify(path: &Path) -> Whiteout {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return Whiteout::None;
    };
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    if name == WH_OPAQUE {
        Whiteout::Opaque(parent.to_path_buf())
    } else if let Some(original) = name.strip_prefix(WH_PREFIX) {
        Whiteout::Remove(parent.join(original))
    } else {
        Whiteout::None
    }
}

/// Join `rel` onto `base`, rejecting any component that could escape `base`
/// (`..`, absolute prefixes, Windows prefixes). Whiteout targets come from
/// untrusted image layers, so this guards the manual deletes that bypass tar's
/// own `unpack_in` traversal checks.
fn safe_join(base: &Path, rel: &Path) -> io::Result<PathBuf> {
    let mut out = base.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsafe path component {other:?} in layer entry {rel:?}"),
                ));
            }
        }
    }
    Ok(out)
}

/// Remove every entry inside `dir` (opaque-directory semantics). No-op when the
/// directory doesn't exist yet (a lower layer hasn't created it).
fn clear_dir(dir: &Path) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        remove_path(&entry?.path())?;
    }
    Ok(())
}

/// Remove a file, directory (recursively), or symlink; ignore if already gone.
fn remove_path(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Read until `buf` is full or EOF; returns bytes filled.
fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    /// Build a tar from `(path, contents)` entries; a `None` content marks a
    /// directory entry.
    fn tar(entries: &[(&str, Option<&[u8]>)]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut b = tar::Builder::new(&mut out);
            b.mode(tar::HeaderMode::Deterministic);
            for (path, content) in entries {
                let mut h = tar::Header::new_gnu();
                match content {
                    Some(data) => {
                        h.set_entry_type(tar::EntryType::Regular);
                        h.set_size(data.len() as u64);
                        h.set_mode(0o644);
                        h.set_cksum();
                        b.append_data(&mut h, path, *data).unwrap();
                    }
                    None => {
                        h.set_entry_type(tar::EntryType::Directory);
                        h.set_size(0);
                        h.set_mode(0o755);
                        h.set_cksum();
                        b.append_data(&mut h, path, std::io::empty()).unwrap();
                    }
                }
            }
            b.finish().unwrap();
        }
        out
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = GzEncoder::new(&mut out, Compression::fast());
        e.write_all(bytes).unwrap();
        e.finish().unwrap();
        out
    }

    #[test]
    fn applies_plain_layer() {
        let dir = tempfile::tempdir().unwrap();
        apply_layer(
            tar(&[("etc/hostname", Some(b"umf"))]).as_slice(),
            dir.path(),
        )
        .expect("apply");
        assert_eq!(fs::read(dir.path().join("etc/hostname")).unwrap(), b"umf");
    }

    #[test]
    fn applies_gzipped_layer() {
        let dir = tempfile::tempdir().unwrap();
        let layer = gzip(&tar(&[("hello", Some(b"world"))]));
        apply_layer(layer.as_slice(), dir.path()).expect("apply gzip");
        assert_eq!(fs::read(dir.path().join("hello")).unwrap(), b"world");
    }

    #[test]
    fn whiteout_removes_lower_layer_file() {
        let dir = tempfile::tempdir().unwrap();
        apply_layer(
            tar(&[("a", Some(b"1")), ("b", Some(b"2"))]).as_slice(),
            dir.path(),
        )
        .unwrap();
        // Upper layer whites out `a`.
        apply_layer(tar(&[(".wh.a", Some(b""))]).as_slice(), dir.path()).unwrap();
        assert!(!dir.path().join("a").exists(), "a should be whited out");
        assert!(dir.path().join("b").is_file(), "b should remain");
    }

    #[test]
    fn opaque_marker_clears_directory() {
        let dir = tempfile::tempdir().unwrap();
        apply_layer(
            tar(&[("d/", None), ("d/x", Some(b"x")), ("d/y", Some(b"y"))]).as_slice(),
            dir.path(),
        )
        .unwrap();
        // Opaque `d` + a fresh entry: only the new entry survives.
        apply_layer(
            tar(&[("d/.wh..wh..opq", Some(b"")), ("d/z", Some(b"z"))]).as_slice(),
            dir.path(),
        )
        .unwrap();
        assert!(!dir.path().join("d/x").exists(), "x cleared by opaque");
        assert!(!dir.path().join("d/y").exists(), "y cleared by opaque");
        assert_eq!(fs::read(dir.path().join("d/z")).unwrap(), b"z");
    }

    #[test]
    fn safe_join_rejects_traversal() {
        // The whiteout delete path bypasses tar's own `unpack_in` guard, so
        // `safe_join` is the boundary: `..` and absolute paths must be refused.
        // (A real malicious image carries such paths in raw tar headers; the
        // safe `tar::Builder` won't even create them, so we test the guard
        // directly.)
        let base = Path::new("/tmp/umf-root");
        assert!(safe_join(base, Path::new("../escape")).is_err());
        assert!(safe_join(base, Path::new("a/../../escape")).is_err());
        assert!(safe_join(base, Path::new("/etc/passwd")).is_err());
        assert_eq!(
            safe_join(base, Path::new("a/b")).expect("clean relative join"),
            base.join("a").join("b"),
        );
    }
}
