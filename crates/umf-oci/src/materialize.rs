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

use std::collections::HashSet;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use thiserror::Error;
use tracing::debug;

use crate::format::{self, Format};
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

/// Apply a single layer tar stream onto `target`, processing OCI whiteouts.
///
/// The stream may be gzip- or zstd-compressed (the two OCI layer codecs,
/// `+gzip` / `+zstd`) or an uncompressed tar; the codec is fingerprinted from
/// the leading magic via [`crate::format::detect`] rather than the descriptor's
/// media type, so a hand-rolled layer is handled the same way. Public for
/// callers that already hold the layer bytes (and for targeted tests);
/// [`materialize_layers`] is the usual entry point.
pub fn apply_layer<R: Read>(source: R, target: &Path) -> io::Result<()> {
    // Peek the leading bytes (enough for the longest compression magic we route
    // on — zstd's 4) and chain them back ahead of the rest, so the codec sniff
    // never consumes data the decoder needs. Same trick as `staging`, kept local
    // so this module stays self-contained.
    let mut reader = io::BufReader::new(source);
    let mut peek = [0u8; 4];
    let n = read_full(&mut reader, &mut peek)?;
    let combined = (&peek[..n]).chain(reader);
    match format::detect(&peek[..n]) {
        Format::Gzip => apply_tar(GzDecoder::new(combined), target),
        Format::Zstd => apply_tar(zstd::stream::read::Decoder::new(combined)?, target),
        // A 4-byte prefix can't reach the `ustar` magic at offset 257, so an
        // uncompressed tar fingerprints as `Unknown` here — that's fine, it
        // falls through to the plain-tar branch.
        _ => apply_tar(combined, target),
    }
}

fn apply_tar<R: Read>(source: R, target: &Path) -> io::Result<()> {
    let mut archive = tar::Archive::new(source);
    archive.set_preserve_permissions(true);
    archive.set_preserve_mtime(true);
    archive.set_unpack_xattrs(false);
    archive.set_overwrite(true);

    // Whiteout application must not depend on intra-layer tar ordering. OCI
    // opaque semantics hide only *lower-layer* content, so a `d/.wh..wh..opq`
    // marker must clear what earlier layers put in `d` while leaving this
    // layer's own `d/*` entries intact — regardless of whether the marker
    // precedes or follows those siblings in the stream (Docker/buildkit emit it
    // first, but a hand-rolled layer may not). We therefore make a single pass
    // that unpacks ordinary entries and *records* the whiteouts, then apply the
    // deletions afterwards, excluding everything this layer wrote. This needs no
    // buffering of entry data and keeps the `safe_descend` containment intact.
    let mut opaque_dirs: Vec<PathBuf> = Vec::new();
    // Absolute paths this layer wrote, so a deferred opaque clear spares
    // same-layer siblings (only lower-layer contents are removed).
    let mut written: HashSet<PathBuf> = HashSet::new();

    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        match classify(&path) {
            Whiteout::Opaque(dir) => {
                // `false`: the dir itself must be real — `clear_dir` reads
                // through a final symlink, so a symlinked opaque target is
                // skipped rather than followed out of `target`. Recorded and
                // applied after the unpack pass: the clear must spare this
                // layer's own `dir/*` entries no matter the stream order.
                if let Some(p) = safe_descend(target, &dir, false)? {
                    opaque_dirs.push(p);
                }
            }
            Whiteout::Remove(victim) => {
                // `true`: the victim itself may be a symlink (a whiteout that
                // replaces a symlink entry) — `remove_path` unlinks it directly
                // without following it. Applied inline: a `.wh.<name>` names one
                // lower-layer path, so its effect is already order-independent.
                if let Some(p) = safe_descend(target, &victim, true)? {
                    remove_path(&p)?;
                }
            }
            Whiteout::None => {
                // `unpack_in` returns false when it refuses an unsafe path
                // (absolute / traversal); we let it skip those silently. Record
                // the destination so a later opaque clear keeps it.
                if entry.unpack_in(target)? {
                    written.insert(target.join(&path));
                }
            }
        }
    }

    // Apply deferred opaque clears, sparing this layer's own writes.
    for dir in &opaque_dirs {
        clear_dir(dir, &written)?;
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

/// Resolve a whiteout target *inside* `base`, refusing to traverse symlinks.
///
/// Whiteout deletes (`clear_dir` / `remove_path`) bypass tar's `unpack_in`
/// traversal guard, so this is the containment boundary. It rejects
/// `..`/absolute components, then walks the path component by component: if an
/// **intermediate** component is a symlink (a layer can plant `evil -> /host`,
/// and the OS would otherwise follow it during the delete), or a component
/// doesn't exist, it returns `None` — the delete is skipped rather than allowed
/// to escape `base`. `allow_final_symlink` lets the *last* component be a
/// symlink: a `.wh.<name>` removing a symlink entry unlinks it directly without
/// traversal, whereas an opaque-dir clear reads *through* a final symlink and so
/// passes `false`.
fn safe_descend(base: &Path, rel: &Path, allow_final_symlink: bool) -> io::Result<Option<PathBuf>> {
    let mut normals = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => normals.push(c),
            Component::CurDir => {}
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unsafe path component {other:?} in layer entry {rel:?}"),
                ));
            }
        }
    }
    let mut cur = base.to_path_buf();
    for (i, c) in normals.iter().enumerate() {
        cur.push(c);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let is_final = i + 1 == normals.len();
                return Ok((is_final && allow_final_symlink).then_some(cur));
            }
            Ok(_) => {}
            // Nothing below an absent component to delete.
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
    }
    Ok(Some(cur))
}

/// Remove every entry inside `dir` (opaque-directory semantics) **except** the
/// paths in `keep` — those the current layer wrote, which opaque markers must
/// not touch (only lower-layer contents are hidden). No-op when the directory
/// doesn't exist yet (a lower layer hasn't created it).
fn clear_dir(dir: &Path, keep: &HashSet<PathBuf>) -> io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let child = entry?.path();
        if keep.contains(&child) {
            continue;
        }
        remove_path(&child)?;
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

/// Read until `buf` is full or EOF; returns bytes filled. Shared with
/// [`crate::staging`], which uses it for the same gzip-magic peek.
pub(crate) fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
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

    fn zstd(bytes: &[u8]) -> Vec<u8> {
        zstd::stream::encode_all(bytes, 3).unwrap()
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
    fn applies_zstd_layer() {
        let dir = tempfile::tempdir().unwrap();
        let layer = zstd(&tar(&[("hello", Some(b"world"))]));
        apply_layer(layer.as_slice(), dir.path()).expect("apply zstd");
        assert_eq!(fs::read(dir.path().join("hello")).unwrap(), b"world");
    }

    #[test]
    fn zstd_whiteout_removes_lower_layer_file() {
        // Whiteouts must be honoured the same way through the zstd decode path.
        let dir = tempfile::tempdir().unwrap();
        apply_layer(
            zstd(&tar(&[("a", Some(b"1")), ("b", Some(b"2"))])).as_slice(),
            dir.path(),
        )
        .unwrap();
        apply_layer(zstd(&tar(&[(".wh.a", Some(b""))])).as_slice(), dir.path()).unwrap();
        assert!(!dir.path().join("a").exists(), "a should be whited out");
        assert!(dir.path().join("b").is_file(), "b should remain");
    }

    /// End-to-end: emit a zstd layer via the producer path
    /// ([`crate::image::LayerSource::from_directory_with`]) and materialize it
    /// back, asserting the rootfs is byte-identical to the source tree. This is
    /// the OCI-2 acceptance round-trip (emit `+zstd` → pull/materialize).
    #[test]
    fn emit_zstd_layer_materializes_to_identical_rootfs() {
        use crate::image::{LayerCompression, LayerSource};

        let src = tempfile::tempdir().unwrap();
        fs::create_dir_all(src.path().join("bin")).unwrap();
        fs::write(src.path().join("bin/hello"), b"echo hi\n").unwrap();
        fs::write(src.path().join("README"), b"hello, umf\n").unwrap();

        let layer = LayerSource::from_directory_with(src.path(), LayerCompression::Zstd)
            .expect("emit zstd");
        // Sanity: the emitted blob really is zstd, not gzip.
        assert_eq!(
            crate::format::detect(&layer.data),
            crate::format::Format::Zstd
        );

        let out = tempfile::tempdir().unwrap();
        apply_layer(layer.data.as_ref(), out.path()).expect("materialize zstd");

        assert_eq!(
            fs::read(out.path().join("bin/hello")).unwrap(),
            b"echo hi\n"
        );
        assert_eq!(
            fs::read(out.path().join("README")).unwrap(),
            b"hello, umf\n"
        );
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
    fn opaque_marker_preserves_same_layer_siblings_written_before_it() {
        // Regression for #242: the opaque clear must not depend on intra-layer
        // tar ordering. Here `d/keep` is emitted BEFORE `d/.wh..wh..opq` in the
        // SAME layer — opaque hides only lower-layer content, so `d/keep` (a
        // same-layer sibling) must survive while the lower-layer `d/old` is gone.
        let dir = tempfile::tempdir().unwrap();
        apply_layer(
            tar(&[("d/", None), ("d/old", Some(b"old"))]).as_slice(),
            dir.path(),
        )
        .unwrap();
        // Marker placed AFTER the sibling it must not delete.
        apply_layer(
            tar(&[
                ("d/", None),
                ("d/keep", Some(b"keep")),
                ("d/.wh..wh..opq", Some(b"")),
            ])
            .as_slice(),
            dir.path(),
        )
        .unwrap();
        assert!(
            !dir.path().join("d/old").exists(),
            "lower-layer d/old must be cleared by the opaque marker"
        );
        assert_eq!(
            fs::read(dir.path().join("d/keep")).unwrap(),
            b"keep",
            "same-layer d/keep (written before the marker) must survive"
        );
    }

    #[test]
    fn safe_descend_rejects_traversal_and_symlinks() {
        let base = tempfile::tempdir().unwrap();
        // `..` / absolute components are refused outright.
        assert!(safe_descend(base.path(), Path::new("../escape"), false).is_err());
        assert!(safe_descend(base.path(), Path::new("a/../../escape"), false).is_err());
        assert!(safe_descend(base.path(), Path::new("/etc/passwd"), false).is_err());

        // A clean, existing relative path resolves.
        fs::create_dir_all(base.path().join("a")).unwrap();
        fs::write(base.path().join("a/b"), b"x").unwrap();
        assert_eq!(
            safe_descend(base.path(), Path::new("a/b"), true).unwrap(),
            Some(base.path().join("a").join("b")),
        );

        // An absent path → None (nothing to delete).
        assert_eq!(
            safe_descend(base.path(), Path::new("a/missing"), true).unwrap(),
            None
        );

        // An intermediate symlink → None (refuse to traverse it).
        std::os::unix::fs::symlink("/tmp", base.path().join("link")).unwrap();
        assert_eq!(
            safe_descend(base.path(), Path::new("link/x"), true).unwrap(),
            None
        );
        // A final symlink is allowed only when the caller will unlink it directly.
        assert_eq!(
            safe_descend(base.path(), Path::new("link"), true).unwrap(),
            Some(base.path().join("link")),
        );
        assert_eq!(
            safe_descend(base.path(), Path::new("link"), false).unwrap(),
            None
        );
    }

    /// Build a malicious layer: a symlink `evil -> <link_target>` followed by an
    /// opaque marker under `evil/` (so `clear_dir` follows the symlink) — plus
    /// a `.wh.<victim>` under `evil/` (so `remove_path` follows it).
    fn symlink_whiteout_layer(link_target: &Path) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut b = tar::Builder::new(&mut out);
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "evil", link_target).unwrap();

            for marker in [".wh..wh..opq", ".wh.victim"] {
                let mut m = tar::Header::new_gnu();
                m.set_entry_type(tar::EntryType::Regular);
                m.set_size(0);
                m.set_mode(0o644);
                m.set_cksum();
                b.append_data(&mut m, format!("evil/{marker}"), std::io::empty())
                    .unwrap();
            }
            b.finish().unwrap();
        }
        out
    }

    /// SECURITY: a whiteout whose path traverses a layer-planted symlink must
    /// NOT delete files outside the target rootfs. A `.wh.` / opaque marker
    /// under a symlinked directory would otherwise make `clear_dir`/`remove_path`
    /// follow the symlink and delete host files.
    #[test]
    fn whiteout_through_symlink_does_not_escape_target() {
        let sentinel = tempfile::tempdir().unwrap();
        fs::write(sentinel.path().join("victim"), b"host data").unwrap();
        fs::write(sentinel.path().join("bystander"), b"host data").unwrap();

        let target = tempfile::tempdir().unwrap();
        let layer = symlink_whiteout_layer(sentinel.path());
        // Applying must not delete anything under the (out-of-tree) sentinel.
        let _ = apply_layer(layer.as_slice(), target.path());

        assert!(
            sentinel.path().join("victim").exists(),
            "whiteout escaped: host file under a symlinked dir was deleted"
        );
        assert!(
            sentinel.path().join("bystander").exists(),
            "opaque marker escaped: host dir contents were cleared"
        );
    }
}
