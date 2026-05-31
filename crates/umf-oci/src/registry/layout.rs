//! On-disk [OCI image layout][spec].
//!
//! Layout v1.0.0:
//!
//! ```text
//! <root>/
//!   oci-layout             {"imageLayoutVersion": "1.0.0"}
//!   index.json             OciImageIndex — references manifests, optionally tagged
//!                          via the `org.opencontainers.image.ref.name` annotation
//!   blobs/sha256/<hex>     content-addressable blob store
//! ```
//!
//! Layouts are interoperable with `crane`, `skopeo`, and any other consumer of the
//! spec. UMF uses this format both for the local registry cache and as the staging
//! area that [`super::client::RegistryClient::pull`] writes into and
//! [`super::client::RegistryClient::push`] reads from.
//!
//! [spec]: https://github.com/opencontainers/image-spec/blob/main/image-layout.md

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use oci_client::manifest::{ImageIndexEntry, OciImageIndex};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use crate::registry::error::RegistryError;

/// The supported OCI image layout version.
///
/// Per the spec this is the only currently-defined value.
pub const IMAGE_LAYOUT_VERSION: &str = "1.0.0";

/// Annotation key used to associate a tag with a manifest descriptor in `index.json`.
///
/// Defined by the OCI image spec; honoured by `crane`, `skopeo`, and other tools.
pub const REF_NAME_ANNOTATION: &str = "org.opencontainers.image.ref.name";

const OCI_LAYOUT_FILE: &str = "oci-layout";
const INDEX_JSON_FILE: &str = "index.json";
const BLOBS_DIR: &str = "blobs";
const SHA256_ALGO: &str = "sha256";
/// Non-spec sidecar caches under `cache/`, kept outside `blobs/` so OCI-layout
/// consumers (skopeo, crane) ignore them and `prune_blobs` (which only walks
/// `blobs/sha256/`) never touches them. Each is content-addressed and GC'd
/// separately: `cache/erofs/` holds erofs-encoded lower layers (issue #95);
/// `cache/blocks/` holds bootable disk images projected by `umf compile`.
const CACHE_DIR: &str = "cache";
const EROFS_CACHE_DIR: &str = "erofs";
const BLOCK_CACHE_DIR: &str = "blocks";

/// Required content of the `oci-layout` marker file at the layout root.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayoutMarker {
    /// Spec version. Currently the only legal value is `"1.0.0"`.
    #[serde(rename = "imageLayoutVersion")]
    pub image_layout_version: String,
}

impl Default for LayoutMarker {
    fn default() -> Self {
        Self {
            image_layout_version: IMAGE_LAYOUT_VERSION.to_string(),
        }
    }
}

/// An on-disk OCI image layout. Operations are synchronous because every byte
/// passes through the local filesystem — no need for `async`.
#[derive(Debug, Clone)]
pub struct ImageLayout {
    root: PathBuf,
}

impl ImageLayout {
    /// Initialise a fresh layout at `root`.
    ///
    /// Creates the directory hierarchy, writes the `oci-layout` marker, and
    /// writes an empty `index.json`. Idempotent against an already-initialised
    /// layout: if `root` already contains one it is opened and returned unchanged.
    pub fn init(root: impl AsRef<Path>) -> Result<Self, RegistryError> {
        let root = root.as_ref().to_path_buf();
        fs::create_dir_all(root.join(BLOBS_DIR).join(SHA256_ALGO))?;
        fs::create_dir_all(root.join(CACHE_DIR).join(EROFS_CACHE_DIR))?;

        let marker_path = root.join(OCI_LAYOUT_FILE);
        if !marker_path.exists() {
            atomic_write_json(&marker_path, &LayoutMarker::default())?;
        }

        let index_path = root.join(INDEX_JSON_FILE);
        if !index_path.exists() {
            atomic_write_json(&index_path, &empty_index())?;
        }

        Self::open(root)
    }

    /// Open an existing layout at `root`, verifying the `oci-layout` marker.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, RegistryError> {
        let root = root.as_ref().to_path_buf();
        let marker_path = root.join(OCI_LAYOUT_FILE);
        let bytes = fs::read(&marker_path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                RegistryError::InvalidLayout(format!(
                    "missing {OCI_LAYOUT_FILE} at {}",
                    root.display()
                ))
            } else {
                RegistryError::Io(e)
            }
        })?;
        let marker: LayoutMarker = serde_json::from_slice(&bytes)?;
        if marker.image_layout_version != IMAGE_LAYOUT_VERSION {
            return Err(RegistryError::InvalidLayout(format!(
                "unsupported imageLayoutVersion {:?} (want {IMAGE_LAYOUT_VERSION})",
                marker.image_layout_version
            )));
        }
        Ok(Self { root })
    }

    /// Filesystem root of the layout.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Filesystem path to the blob with `digest`. The file may or may not exist.
    ///
    /// `digest` must be in the spec form `algo:hex`; only `sha256` is supported.
    pub fn blob_path(&self, digest: &str) -> Result<PathBuf, RegistryError> {
        // `split_digest` enforces `algo == sha256` + a hex-only `hex` half,
        // so the joined path stays inside `blobs/sha256/`.
        let (algo, hex) = split_digest(digest)?;
        Ok(self.root.join(BLOBS_DIR).join(algo).join(hex))
    }

    /// Filesystem path to the erofs-encoded form of the layer whose
    /// uncompressed-tar digest (OCI `diff_id`) is `diff_id`. The file may
    /// or may not exist; [`crate::erofs::ensure_layer_erofs`] produces it.
    ///
    /// Content-addressed on the diff_id, so a base layer shared across
    /// images resolves to one erofs file (cross-image dedup). `diff_id`
    /// must be in spec form `sha256:hex`.
    pub fn erofs_cache_path(&self, diff_id: &str) -> Result<PathBuf, RegistryError> {
        let (_algo, hex) = split_digest(diff_id)?;
        Ok(self
            .root
            .join(CACHE_DIR)
            .join(EROFS_CACHE_DIR)
            .join(format!("{hex}.erofs")))
    }

    /// Filesystem path to the bootable disk image projected from the OS image
    /// whose manifest digest is `image_digest`, for the projection `variant`
    /// (a hex fingerprint of the compile parameters — geometry, filesystem,
    /// bootloader, …). The file may or may not exist; `umf compile` produces
    /// it. Content-addressed on the source image, so the same image + the same
    /// parameters resolve to one cached block.
    ///
    /// Like [`Self::erofs_cache_path`], a non-spec sidecar under `cache/` —
    /// never pushed and never part of the OCI index.
    pub fn block_cache_path(
        &self,
        image_digest: &str,
        variant: &str,
    ) -> Result<PathBuf, RegistryError> {
        let (_algo, hex) = split_digest(image_digest)?;
        // `variant` is joined into the path, so gate it to hex like the digest
        // half — keeps traversal and absolute paths un-representable.
        if variant.is_empty() || !variant.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(RegistryError::MalformedDigest(format!(
                "block-cache variant must be non-empty hex, got {variant:?}"
            )));
        }
        Ok(self
            .root
            .join(CACHE_DIR)
            .join(BLOCK_CACHE_DIR)
            .join(hex)
            .join(format!("{variant}.img")))
    }

    /// Whether the layout contains a blob with `digest`.
    pub fn has_blob(&self, digest: &str) -> bool {
        self.blob_path(digest).map(|p| p.exists()).unwrap_or(false)
    }

    /// Read a blob, verifying its sha256 matches `digest`.
    pub fn read_blob(&self, digest: &str) -> Result<Vec<u8>, RegistryError> {
        let path = self.blob_path(digest)?;
        let bytes = fs::read(path)?;
        let computed = sha256_digest(&bytes);
        if computed != digest {
            return Err(RegistryError::DigestMismatch {
                expected: digest.to_string(),
                found: computed,
            });
        }
        Ok(bytes)
    }

    /// Write `data` as a blob. The digest is computed and returned.
    ///
    /// If a blob with the same digest already exists, this is a no-op (content
    /// addressing — equal digest implies equal content).
    pub fn write_blob(&self, data: &[u8]) -> Result<String, RegistryError> {
        let digest = sha256_digest(data);
        self.write_blob_with_digest(data, &digest)?;
        Ok(digest)
    }

    /// Write `data` as a blob, verifying its sha256 matches `expected_digest`.
    ///
    /// Use this when the digest is known up front (taken from a manifest
    /// descriptor). The blob is written atomically: bytes go to a temp file
    /// alongside the target, are synced, then renamed into place.
    pub fn write_blob_with_digest(
        &self,
        data: &[u8],
        expected_digest: &str,
    ) -> Result<(), RegistryError> {
        let computed = sha256_digest(data);
        if computed != expected_digest {
            return Err(RegistryError::DigestMismatch {
                expected: expected_digest.to_string(),
                found: computed,
            });
        }
        let dest = self.blob_path(expected_digest)?;
        if dest.exists() {
            return Ok(());
        }
        atomic_write_bytes(&dest, data)
    }

    /// Read and parse `index.json`.
    pub fn read_index(&self) -> Result<OciImageIndex, RegistryError> {
        let path = self.root.join(INDEX_JSON_FILE);
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Replace `index.json` atomically.
    pub fn write_index(&self, index: &OciImageIndex) -> Result<(), RegistryError> {
        atomic_write_json(&self.root.join(INDEX_JSON_FILE), index)
    }

    /// Insert or replace the entry whose `org.opencontainers.image.ref.name`
    /// annotation matches `ref_name`. Used by the registry client to record
    /// `tag → manifest digest` associations after a pull, and looked up by
    /// `push` to find the manifest to upload.
    pub fn upsert_ref(
        &self,
        ref_name: &str,
        mut entry: ImageIndexEntry,
    ) -> Result<(), RegistryError> {
        let mut index = self.read_index()?;
        let annotations = entry.annotations.get_or_insert_with(Default::default);
        annotations.insert(REF_NAME_ANNOTATION.to_string(), ref_name.to_string());

        index
            .manifests
            .retain(|e| ref_name_of(e).as_deref() != Some(ref_name));
        index.manifests.push(entry);

        self.write_index(&index)
    }

    /// Find the entry whose `ref.name` annotation matches `ref_name`.
    pub fn lookup_ref(&self, ref_name: &str) -> Result<Option<ImageIndexEntry>, RegistryError> {
        let index = self.read_index()?;
        Ok(index
            .manifests
            .into_iter()
            .find(|e| ref_name_of(e).as_deref() == Some(ref_name)))
    }

    /// List every (ref_name, entry) pair currently in `index.json`.
    /// Order matches the on-disk index — what `umf images` displays.
    pub fn list_refs(&self) -> Result<Vec<(String, ImageIndexEntry)>, RegistryError> {
        let index = self.read_index()?;
        Ok(index
            .manifests
            .into_iter()
            .filter_map(|e| ref_name_of(&e).map(|n| (n, e)))
            .collect())
    }

    /// Drop the entry whose `ref.name` matches `ref_name`. Returns
    /// `true` when something was removed, `false` when the ref
    /// wasn't present. Blobs are untouched — use
    /// [`Self::prune_blobs`] after one or more removes to GC any
    /// blobs no longer reachable from the index.
    pub fn remove_ref(&self, ref_name: &str) -> Result<bool, RegistryError> {
        let mut index = self.read_index()?;
        let before = index.manifests.len();
        index
            .manifests
            .retain(|e| ref_name_of(e).as_deref() != Some(ref_name));
        let removed = before != index.manifests.len();
        if removed {
            self.write_index(&index)?;
        }
        Ok(removed)
    }

    /// Walk every manifest currently in the index, recurse through
    /// referenced manifests + configs + layers, and delete any
    /// `blobs/sha256/<hex>` file that isn't in the reachable set.
    /// Returns `(blobs_removed, bytes_freed)`.
    ///
    /// Best-effort I/O: a file that fails to delete is logged and
    /// the rest of the prune continues. Index updates are not made
    /// here — the index is what defines reachability.
    ///
    /// If a manifest referenced by the index is on disk but corrupt (its bytes
    /// don't match its digest), the reachability walk can't enumerate its
    /// config + layers, so the prune aborts with [`RegistryError::DigestMismatch`]
    /// rather than risk deleting those still-referenced blobs (issue #243). A
    /// genuinely-absent referenced manifest is a no-op leaf and does not abort.
    pub fn prune_blobs(&self) -> Result<(usize, u64), RegistryError> {
        use std::collections::HashSet;

        let index = self.read_index()?;
        let mut reachable: HashSet<String> = HashSet::new();
        for entry in &index.manifests {
            self.collect_reachable(&entry.digest, &mut reachable)?;
        }

        let blobs_dir = self.root.join(BLOBS_DIR).join(SHA256_ALGO);
        prune_dir(
            &blobs_dir,
            PruneKind::File,
            // Each `blobs/sha256/<hex>` file's digest is `sha256:<hex>`.
            |name| name.to_str().map(|n| format!("{SHA256_ALGO}:{n}")),
            |digest| reachable.contains(digest),
        )
    }

    /// GC the erofs lower-layer cache (issue #95 follow-up): delete every
    /// `cache/erofs/<hex>.erofs` whose diff_id (`sha256:<hex>`) is no
    /// longer reachable from any manifest in the index. Returns
    /// `(files_removed, bytes_freed)`.
    ///
    /// Companion to [`Self::prune_blobs`] — that one GCs `blobs/sha256/`
    /// by blob digest; this one GCs the erofs sidecar by layer diff_id.
    /// Best-effort I/O: a file that won't delete is skipped.
    pub fn prune_erofs_cache(&self) -> Result<(usize, u64), RegistryError> {
        use std::collections::HashSet;

        let index = self.read_index()?;
        let mut reachable: HashSet<String> = HashSet::new();
        for entry in &index.manifests {
            self.collect_reachable_diff_ids(&entry.digest, &mut reachable)?;
        }

        let erofs_dir = self.root.join(CACHE_DIR).join(EROFS_CACHE_DIR);
        prune_dir(
            &erofs_dir,
            PruneKind::File,
            // `cache/erofs/<hex>.erofs` → diff_id `sha256:<hex>`; non-`.erofs`
            // entries return None and are skipped.
            |name| {
                name.to_str()
                    .and_then(|n| n.strip_suffix(".erofs"))
                    .map(|hex| format!("{SHA256_ALGO}:{hex}"))
            },
            |diff_id| reachable.contains(diff_id),
        )
    }

    /// GC the block cache: delete every `cache/blocks/<hex>/` subtree whose
    /// source image manifest (`sha256:<hex>`) is no longer present in the
    /// index. Returns `(subtrees_removed, bytes_freed)`. Blocks are regenerable
    /// (`umf compile` recreates them on demand), so pruning them alongside
    /// images is always safe.
    ///
    /// Unlike [`Self::prune_erofs_cache`] (which keys on layer diff_ids), a
    /// block is keyed by the *manifest* digest the operator compiled, so
    /// liveness is the set of manifest digests in `index.json`. (Multi-arch
    /// child manifests aren't walked yet — the single-platform case covers
    /// today's `umf compile`.)
    pub fn prune_block_cache(&self) -> Result<(usize, u64), RegistryError> {
        use std::collections::HashSet;

        let index = self.read_index()?;
        let live: HashSet<String> = index.manifests.iter().map(|m| m.digest.clone()).collect();

        let blocks_dir = self.root.join(CACHE_DIR).join(BLOCK_CACHE_DIR);
        prune_dir(
            &blocks_dir,
            PruneKind::Dir,
            // Each `cache/blocks/<hex>/` subtree keys on manifest `sha256:<hex>`.
            |name| name.to_str().map(|n| format!("{SHA256_ALGO}:{n}")),
            |digest| live.contains(digest),
        )
    }
}

impl ImageLayout {
    /// Walk a manifest (or index) blob's transitive reachable set —
    /// config + layers + (for index) child manifests. Adds every visited
    /// digest to `out`, including the starting one. Shared by
    /// [`Self::prune_blobs`] and the archive exporter ([`crate::archive`]) so
    /// the two GC walks can't drift.
    ///
    /// Error handling is deliberately asymmetric to keep `prune_blobs` from
    /// GC'ing blobs that are still referenced (issue #243). The `digest`
    /// passed here is reachable *by construction* — it comes from `index.json`
    /// or a parent manifest — so we must never silently drop its subtree:
    ///
    /// - **Genuinely absent** ([`RegistryError::Io`] with
    ///   [`std::io::ErrorKind::NotFound`]) → leaf. There is no blob on disk, so
    ///   there are no children to reach and nothing to prune under it.
    /// - **Present but corrupt** ([`RegistryError::DigestMismatch`]) → the blob
    ///   is on disk but its bytes don't hash to `digest`, so we can't trust
    ///   (or even parse) its config/layer references. Returning the error
    ///   aborts the prune rather than treating the manifest as a leaf — which
    ///   would mark its still-referenced config + layers unreachable and delete
    ///   them.
    /// - **Malformed digest / other I/O** (any other [`RegistryError`]) →
    ///   propagated for the same reason: a digest we can't resolve is not safe
    ///   to assume childless.
    ///
    /// A blob that reads back *with a matching digest* but fails to parse as an
    /// OCI manifest is a real leaf (a layer / config / unknown artifact), not
    /// corruption, and is treated as such.
    pub(crate) fn collect_reachable(
        &self,
        digest: &str,
        out: &mut std::collections::HashSet<String>,
    ) -> Result<(), RegistryError> {
        if !out.insert(digest.to_string()) {
            return Ok(()); // already walked
        }
        let bytes = match self.read_blob(digest) {
            Ok(b) => b,
            // Genuinely absent: no blob, no children — a safe leaf.
            Err(RegistryError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(());
            }
            // Corrupt / unresolvable but referenced by the index: do NOT treat
            // as a leaf (that would prune its config + layers). Abort instead.
            Err(e) => return Err(e),
        };
        let Ok(parsed) = serde_json::from_slice::<oci_client::manifest::OciManifest>(&bytes) else {
            return Ok(()); // not a manifest — leaf blob (layer / config / unknown)
        };
        match parsed {
            oci_client::manifest::OciManifest::Image(m) => {
                out.insert(m.config.digest.clone());
                for layer in &m.layers {
                    out.insert(layer.digest.clone());
                }
            }
            oci_client::manifest::OciManifest::ImageIndex(index) => {
                for child in &index.manifests {
                    self.collect_reachable(&child.digest, out)?;
                }
            }
        }
        Ok(())
    }

    /// Walk a manifest (or index) and collect the **diff_ids** of every
    /// reachable image's layers, read from each image config's
    /// `rootfs.diff_ids`. Drives [`Self::prune_erofs_cache`], whose cache
    /// is keyed on diff_id (not blob digest). Missing/garbled blobs are
    /// treated as leaves.
    fn collect_reachable_diff_ids(
        &self,
        digest: &str,
        out: &mut std::collections::HashSet<String>,
    ) -> Result<(), RegistryError> {
        let Ok(bytes) = self.read_blob(digest) else {
            return Ok(());
        };
        let Ok(parsed) = serde_json::from_slice::<oci_client::manifest::OciManifest>(&bytes) else {
            return Ok(());
        };
        match parsed {
            oci_client::manifest::OciManifest::Image(m) => {
                if let Ok(cfg_bytes) = self.read_blob(&m.config.digest)
                    && let Ok(cfg) = serde_json::from_slice::<serde_json::Value>(&cfg_bytes)
                    && let Some(ids) = cfg
                        .get("rootfs")
                        .and_then(|r| r.get("diff_ids"))
                        .and_then(|d| d.as_array())
                {
                    for id in ids.iter().filter_map(serde_json::Value::as_str) {
                        out.insert(id.to_string());
                    }
                }
            }
            oci_client::manifest::OciManifest::ImageIndex(index) => {
                for child in &index.manifests {
                    self.collect_reachable_diff_ids(&child.digest, out)?;
                }
            }
        }
        Ok(())
    }
}

/// Compute the sha256 of `data` and return it in OCI form (`sha256:<lower-hex>`).
pub fn sha256_digest(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{SHA256_ALGO}:{}", hex::encode(hasher.finalize()))
}

/// Split a spec-form digest `algo:hex` into its parts, enforcing the only
/// supported algorithm (`sha256`).
///
/// The `hex` half is required to be non-empty and **purely hexadecimal**.
/// [`ImageLayout::blob_path`], [`ImageLayout::erofs_cache_path`], and
/// [`ImageLayout::block_cache_path`] all join `hex` straight into a
/// filesystem path, and digests arrive from untrusted image
/// manifests/configs — so a `hex` containing `/`, `.`, `\`, or a second
/// `:` would let a malicious `diff_id` (e.g. `sha256:../../etc/x` or
/// `sha256:/abs/path`) escape the layout via `PathBuf::join`. Restricting
/// `hex` to `[0-9a-fA-F]` makes traversal and absolute paths
/// un-representable; the charset gate is the security boundary, so it lives
/// here at the single chokepoint. The algorithm check lives here too — a
/// non-`sha256` algorithm yields [`RegistryError::MalformedDigest`].
pub(crate) fn split_digest(digest: &str) -> Result<(&str, &str), RegistryError> {
    let (algo, hex) = digest
        .split_once(':')
        .filter(|(algo, hex)| {
            !algo.is_empty() && !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
        })
        .ok_or_else(|| RegistryError::MalformedDigest(digest.to_string()))?;
    if algo != SHA256_ALGO {
        return Err(RegistryError::MalformedDigest(format!(
            "unsupported digest algorithm {algo:?}"
        )));
    }
    Ok((algo, hex))
}

/// Whether a [`prune_dir`] entry is a single file or a subtree — controls
/// the directory-entry filter, the size accounting, and the removal call.
#[derive(Clone, Copy)]
enum PruneKind {
    /// `blobs/sha256/<hex>` / `cache/erofs/<hex>.erofs` — a file. Size is the
    /// file length; removal is `remove_file`. No file-type filter (the
    /// original loops removed whatever was at the path).
    File,
    /// `cache/blocks/<hex>/` — a subtree. Non-directory entries are skipped;
    /// size is the recursive sum; removal is `remove_dir_all`.
    Dir,
}

/// Shared GC skeleton for the three prune loops: read `dir`, map each entry's
/// filename to a liveness key via `key_of` (returning `None` skips the entry),
/// keep entries whose key `is_live`, and best-effort remove the rest while
/// tallying freed bytes. Returns `(removed, bytes_freed)`.
///
/// A missing `dir` is a no-op `(0, 0)` (nothing has been cached yet). I/O is
/// best-effort: an entry that won't delete is left in place and not counted,
/// matching the prior per-loop behavior.
fn prune_dir(
    dir: &Path,
    kind: PruneKind,
    key_of: impl Fn(&std::ffi::OsStr) -> Option<String>,
    is_live: impl Fn(&str) -> bool,
) -> Result<(usize, u64), RegistryError> {
    if !dir.is_dir() {
        return Ok((0, 0));
    }
    let mut removed = 0_usize;
    let mut bytes_freed = 0_u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        // `Dir` kind filters to subdirectories (and propagates a file-type
        // error, as the block-cache loop did); `File` kind takes any entry.
        if matches!(kind, PruneKind::Dir) && !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(key) = key_of(&entry.file_name()) else {
            continue;
        };
        if is_live(&key) {
            continue;
        }
        match kind {
            PruneKind::File => {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                if fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                    bytes_freed += size;
                }
            }
            PruneKind::Dir => {
                let size = dir_size(&entry.path());
                if fs::remove_dir_all(entry.path()).is_ok() {
                    removed += 1;
                    bytes_freed += size;
                }
            }
        }
    }
    Ok((removed, bytes_freed))
}

/// Sum the byte size of every regular file under `path`, recursively.
/// Best-effort: unreadable entries contribute 0.
fn dir_size(path: &Path) -> u64 {
    let mut total = 0;
    let Ok(rd) = fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        match entry.file_type() {
            Ok(ft) if ft.is_dir() => total += dir_size(&entry.path()),
            Ok(_) => total += entry.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => {}
        }
    }
    total
}

fn ref_name_of(entry: &ImageIndexEntry) -> Option<String> {
    entry
        .annotations
        .as_ref()
        .and_then(|a| a.get(REF_NAME_ANNOTATION).cloned())
}

fn empty_index() -> OciImageIndex {
    OciImageIndex {
        schema_version: 2,
        media_type: Some(oci_client::manifest::OCI_IMAGE_INDEX_MEDIA_TYPE.to_string()),
        manifests: Vec::new(),
        artifact_type: None,
        annotations: None,
    }
}

fn atomic_write_bytes(dest: &Path, data: &[u8]) -> Result<(), RegistryError> {
    let parent = dest.parent().ok_or_else(|| {
        RegistryError::InvalidLayout(format!("blob path has no parent: {}", dest.display()))
    })?;
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| RegistryError::Io(e.error))?;
    Ok(())
}

fn atomic_write_json<T: Serialize>(dest: &Path, value: &T) -> Result<(), RegistryError> {
    let parent = dest.parent().ok_or_else(|| {
        RegistryError::InvalidLayout(format!("json path has no parent: {}", dest.display()))
    })?;
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, value)?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;
    tmp.persist(dest).map_err(|e| RegistryError::Io(e.error))?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sha256_matches_known_vector() {
        // "" → sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855
        assert_eq!(
            sha256_digest(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn init_creates_marker_and_index() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init layout");
        assert_eq!(layout.root(), dir.path());
        assert!(dir.path().join("oci-layout").is_file());
        assert!(dir.path().join("index.json").is_file());
        assert!(dir.path().join("blobs/sha256").is_dir());
    }

    #[test]
    fn init_is_idempotent() {
        let dir = tempdir().expect("tempdir");
        let _ = ImageLayout::init(dir.path()).expect("init 1");
        let _ = ImageLayout::init(dir.path()).expect("init 2");
        let marker = fs::read_to_string(dir.path().join("oci-layout")).expect("read marker");
        let parsed: LayoutMarker = serde_json::from_str(&marker).expect("parse marker");
        assert_eq!(parsed.image_layout_version, IMAGE_LAYOUT_VERSION);
    }

    #[test]
    fn open_rejects_missing_marker() {
        let dir = tempdir().expect("tempdir");
        let err = ImageLayout::open(dir.path()).expect_err("must fail");
        assert!(matches!(err, RegistryError::InvalidLayout(_)));
    }

    #[test]
    fn open_rejects_bad_version() {
        let dir = tempdir().expect("tempdir");
        fs::write(
            dir.path().join("oci-layout"),
            br#"{"imageLayoutVersion":"9.9.9"}"#,
        )
        .expect("write marker");
        let err = ImageLayout::open(dir.path()).expect_err("must fail");
        assert!(matches!(err, RegistryError::InvalidLayout(_)));
    }

    #[test]
    fn write_blob_round_trips() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let payload = b"hello, umf";
        let digest = layout.write_blob(payload).expect("write blob");
        assert!(layout.has_blob(&digest));
        let read = layout.read_blob(&digest).expect("read blob");
        assert_eq!(read, payload);
    }

    #[test]
    fn write_blob_with_digest_rejects_mismatch() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = layout
            .write_blob_with_digest(
                b"hello",
                "sha256:0000000000000000000000000000000000000000000000000000000000000000",
            )
            .expect_err("must fail");
        assert!(matches!(err, RegistryError::DigestMismatch { .. }));
    }

    #[test]
    fn block_cache_path_form_and_validation() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let hex = "ab".repeat(32);
        let digest = format!("sha256:{hex}");
        let p = layout
            .block_cache_path(&digest, "00ff")
            .expect("valid path");
        assert_eq!(
            p.file_name().expect("file name"),
            std::ffi::OsStr::new("00ff.img")
        );
        assert_eq!(
            p.parent().expect("parent").file_name().expect("dir name"),
            std::ffi::OsStr::new(hex.as_str()),
        );
        // Reuses `split_digest`, so a traversal-laced digest is rejected.
        assert!(
            layout
                .block_cache_path("sha256:../../etc/x", "00ff")
                .is_err()
        );
        // `variant` is joined into the path → must be non-empty hex.
        assert!(layout.block_cache_path(&digest, "../x").is_err());
        assert!(layout.block_cache_path(&digest, "").is_err());
    }

    #[test]
    fn prune_block_cache_keeps_referenced_removes_orphans() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let live_hex = "11".repeat(32);
        layout
            .upsert_ref(
                "os:latest",
                ImageIndexEntry {
                    media_type: oci_client::manifest::OCI_IMAGE_MEDIA_TYPE.to_string(),
                    digest: format!("sha256:{live_hex}"),
                    size: 7,
                    platform: None,
                    annotations: None,
                },
            )
            .expect("upsert");

        let orphan_hex = "22".repeat(32);
        let blocks = dir.path().join(CACHE_DIR).join(BLOCK_CACHE_DIR);
        for hex in [&live_hex, &orphan_hex] {
            let d = blocks.join(hex);
            fs::create_dir_all(&d).expect("mkdir block dir");
            fs::write(d.join("deadbeef.img"), b"DISK").expect("write block");
        }

        let (removed, bytes_freed) = layout.prune_block_cache().expect("prune");
        assert_eq!(removed, 1, "only the orphan subtree should be removed");
        assert_eq!(bytes_freed, 4, "freed the orphan's 4-byte block");
        assert!(blocks.join(&live_hex).is_dir(), "referenced block kept");
        assert!(!blocks.join(&orphan_hex).exists(), "orphan block removed");
    }

    #[test]
    fn write_blob_dedups_by_digest() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let a = layout.write_blob(b"identical").expect("first write");
        let b = layout.write_blob(b"identical").expect("second write");
        assert_eq!(a, b);
    }

    #[test]
    fn upsert_and_lookup_ref() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let entry = ImageIndexEntry {
            media_type: oci_client::manifest::OCI_IMAGE_MEDIA_TYPE.to_string(),
            digest: "sha256:11111111111111111111111111111111111111111111111111111111111111aa"
                .into(),
            size: 7,
            platform: None,
            annotations: None,
        };
        layout
            .upsert_ref("alpine:latest", entry.clone())
            .expect("upsert");
        let found = layout
            .lookup_ref("alpine:latest")
            .expect("lookup")
            .expect("present");
        assert_eq!(found.digest, entry.digest);
        // Re-inserting under the same ref name must not duplicate.
        layout
            .upsert_ref("alpine:latest", entry)
            .expect("re-upsert");
        let index = layout.read_index().expect("index");
        assert_eq!(index.manifests.len(), 1);
    }

    #[test]
    fn blob_path_rejects_non_sha256() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let err = layout.blob_path("sha512:abc").expect_err("must reject");
        assert!(matches!(err, RegistryError::MalformedDigest(_)));
    }

    #[test]
    fn blob_path_rejects_malformed_digest() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        for bad in ["", ":abc", "sha256:", "no-colon"] {
            assert!(matches!(
                layout.blob_path(bad).expect_err("must reject"),
                RegistryError::MalformedDigest(_)
            ));
        }
    }

    /// A non-hex `hex` half (path separators, `..`, absolute path) must be
    /// rejected before it can be joined into a filesystem path — otherwise
    /// a malicious image's digest / diff_id escapes the layout (see #150).
    #[test]
    fn digest_paths_reject_traversal_hex() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");
        let payloads = [
            "sha256:../../etc/passwd",
            "sha256:/etc/cron.d/pwn",
            "sha256:..",
            "sha256:abc/def",
            "sha256:a.b",
        ];
        for bad in payloads {
            assert!(
                matches!(
                    layout.blob_path(bad).expect_err("blob_path must reject"),
                    RegistryError::MalformedDigest(_)
                ),
                "blob_path accepted traversal digest {bad:?}"
            );
            assert!(
                matches!(
                    layout
                        .erofs_cache_path(bad)
                        .expect_err("erofs_cache_path must reject"),
                    RegistryError::MalformedDigest(_)
                ),
                "erofs_cache_path accepted traversal diff_id {bad:?}"
            );
        }
        // A well-formed sha256 still resolves to a path inside the layout.
        let good = format!("sha256:{}", "ab".repeat(32));
        assert!(layout.erofs_cache_path(&good).is_ok());
        assert!(layout.blob_path(&good).is_ok());
    }

    #[test]
    fn prune_erofs_cache_removes_orphans_keeps_referenced() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        // A config whose rootfs.diff_ids references one layer.
        let referenced = format!("{SHA256_ALGO}:{}", "11".repeat(32));
        let cfg = serde_json::json!({
            "architecture": "amd64", "os": "linux", "config": {},
            "rootfs": { "type": "layers", "diff_ids": [referenced] }
        });
        let cfg_bytes = serde_json::to_vec(&cfg).expect("cfg json");
        let cfg_digest = layout.write_blob(&cfg_bytes).expect("write cfg");
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "mediaType": "application/vnd.oci.image.config.v1+json",
                        "digest": cfg_digest, "size": cfg_bytes.len() },
            "layers": []
        });
        let m_bytes = serde_json::to_vec(&manifest).expect("manifest json");
        let m_digest = layout.write_blob(&m_bytes).expect("write manifest");
        layout
            .upsert_ref(
                "example.invalid/erofs-gc:1",
                ImageIndexEntry {
                    media_type: "application/vnd.oci.image.manifest.v1+json".to_string(),
                    digest: m_digest,
                    size: m_bytes.len() as i64,
                    platform: None,
                    annotations: None,
                },
            )
            .expect("upsert ref");

        // One erofs file for the referenced diff_id, one orphan.
        let referenced_erofs = layout.erofs_cache_path(&referenced).expect("ref path");
        fs::write(&referenced_erofs, b"erofs-referenced").expect("write ref erofs");
        let orphan = format!("{SHA256_ALGO}:{}", "22".repeat(32));
        let orphan_erofs = layout.erofs_cache_path(&orphan).expect("orphan path");
        fs::write(&orphan_erofs, b"erofs-orphan").expect("write orphan erofs");

        let (removed, bytes) = layout.prune_erofs_cache().expect("prune erofs");
        assert_eq!(removed, 1, "only the orphan should be removed");
        assert_eq!(bytes, b"erofs-orphan".len() as u64);
        assert!(referenced_erofs.exists(), "referenced erofs must survive");
        assert!(!orphan_erofs.exists(), "orphan erofs must be gone");
    }

    /// Regression for #243: a manifest that is still referenced by `index.json`
    /// but whose on-disk blob is corrupt (digest no longer matches) must not be
    /// treated as a leaf. If it were, its config + layers would be deemed
    /// unreachable and `prune_blobs` would delete them. Instead the prune must
    /// abort with a digest mismatch and leave every blob untouched.
    #[test]
    fn prune_blobs_keeps_subtree_of_referenced_corrupt_manifest() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        // A config + a single layer, both written as real blobs.
        let cfg = serde_json::json!({
            "architecture": "amd64", "os": "linux", "config": {},
            "rootfs": { "type": "layers", "diff_ids": [] }
        });
        let cfg_bytes = serde_json::to_vec(&cfg).expect("cfg json");
        let cfg_digest = layout.write_blob(&cfg_bytes).expect("write cfg");
        let layer_bytes = b"a layer blob".to_vec();
        let layer_digest = layout.write_blob(&layer_bytes).expect("write layer");

        // A manifest tying them together.
        let manifest = serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": { "mediaType": "application/vnd.oci.image.config.v1+json",
                        "digest": cfg_digest, "size": cfg_bytes.len() },
            "layers": [ { "mediaType": "application/vnd.oci.image.layer.v1.tar",
                          "digest": layer_digest, "size": layer_bytes.len() } ]
        });
        let m_bytes = serde_json::to_vec(&manifest).expect("manifest json");
        let m_digest = layout.write_blob(&m_bytes).expect("write manifest");

        // The index references the manifest by its (correct) digest.
        layout
            .upsert_ref(
                "example.invalid/corrupt-gc:1",
                ImageIndexEntry {
                    media_type: "application/vnd.oci.image.manifest.v1+json".to_string(),
                    digest: m_digest.clone(),
                    size: m_bytes.len() as i64,
                    platform: None,
                    annotations: None,
                },
            )
            .expect("upsert ref");

        // Corrupt the manifest blob in place: overwrite its bytes so the file
        // still exists at `blobs/sha256/<hex>` but no longer hashes to its
        // digest. read_blob() will now return DigestMismatch.
        let manifest_path = layout.blob_path(&m_digest).expect("manifest path");
        fs::write(&manifest_path, b"corrupted-not-json").expect("corrupt manifest");
        assert!(
            matches!(
                layout.read_blob(&m_digest),
                Err(RegistryError::DigestMismatch { .. })
            ),
            "precondition: corrupt manifest must read as a digest mismatch"
        );

        // Prune must refuse to proceed rather than GC the referenced subtree.
        let err = layout
            .prune_blobs()
            .expect_err("prune must abort on a referenced corrupt manifest");
        assert!(
            matches!(err, RegistryError::DigestMismatch { .. }),
            "expected DigestMismatch, got {err:?}"
        );

        // Crucially, the config + layer blobs are still on disk.
        assert!(layout.has_blob(&cfg_digest), "config blob must survive");
        assert!(layout.has_blob(&layer_digest), "layer blob must survive");
    }

    /// Counterpart to the corrupt-manifest case: a manifest that is referenced
    /// by the index but genuinely *absent* on disk is a safe leaf. The walk
    /// treats it as childless and the prune completes (it cannot reach, and so
    /// will not retain, any config/layers — but it also doesn't have any other
    /// referenced blob to drop here). This guards the NotFound vs DigestMismatch
    /// split from regressing back to "swallow every error".
    #[test]
    fn prune_blobs_tolerates_referenced_absent_manifest() {
        let dir = tempdir().expect("tempdir");
        let layout = ImageLayout::init(dir.path()).expect("init");

        // Reference a manifest digest for which no blob was ever written.
        let absent = format!("{SHA256_ALGO}:{}", "33".repeat(32));
        layout
            .upsert_ref(
                "example.invalid/absent-gc:1",
                ImageIndexEntry {
                    media_type: "application/vnd.oci.image.manifest.v1+json".to_string(),
                    digest: absent,
                    size: 0,
                    platform: None,
                    annotations: None,
                },
            )
            .expect("upsert ref");

        // No blob on disk → nothing to remove, and no abort.
        let (removed, bytes) = layout
            .prune_blobs()
            .expect("prune must tolerate a genuinely-absent referenced manifest");
        assert_eq!(removed, 0);
        assert_eq!(bytes, 0);
    }
}
