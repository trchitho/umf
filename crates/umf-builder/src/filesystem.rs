//! ROOTFS partition writer — pack a [`BuildStaging`] tree as a SquashFS
//! image and write it into a partition slice of the disk.
//!
//! Round 3, issue #17. We needed a pure-Rust way to populate the ROOTFS
//! partition; no Rust crate currently writes ext4, so we adopt SquashFS via
//! [`backhand`]. SquashFS is read-only at boot, which is fine for the v1
//! immutable-VM-image shape — mutable rootfs use cases (RUN steps that
//! mutate the rootfs at runtime, in-place upgrades) will need a follow-up
//! that swaps SquashFS for an ext4 emitter (or a layered overlay scheme).
//!
//! The on-disk partition holds the raw SquashFS bytes (no outer filesystem
//! header), starting at the partition's first sector. The Linux kernel
//! mounts it directly with `root=/dev/sda2 rootfstype=squashfs` (the second
//! partition follows the ESP in our GPT layout).

use std::fs::Metadata;
use std::io::{Seek, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use backhand::{FilesystemWriter, NodeHeader};
use thiserror::Error;
use tracing::{debug, info};
use walkdir::WalkDir;

use umf_oci::staging::BuildStaging;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by [`write_squashfs_from_staging`].
#[derive(Debug, Error)]
pub enum FilesystemError {
    /// Underlying I/O error walking or reading the staging tree.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),

    /// Underlying [`backhand`] error packing or writing the SquashFS image.
    #[error("squashfs: {0}")]
    Squashfs(String),

    /// `walkdir` traversal error.
    #[error("walking staging: {0}")]
    Walk(#[from] walkdir::Error),
}

impl From<backhand::BackhandError> for FilesystemError {
    fn from(value: backhand::BackhandError) -> Self {
        Self::Squashfs(value.to_string())
    }
}

// ── Result ──────────────────────────────────────────────────────────────────

/// Summary of a SquashFS write.
#[derive(Debug, Clone)]
pub struct SquashfsWriteReport {
    /// Number of regular files written.
    pub files: usize,
    /// Number of directories written (excluding the implicit root).
    pub directories: usize,
    /// Number of symlinks written.
    pub symlinks: usize,
    /// Number of staging entries we skipped (character / block / fifo /
    /// socket nodes — unsupported in v1).
    pub skipped_special_nodes: usize,
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Pack the contents of `staging` into a SquashFS image and write it to
/// `output`.
///
/// The writer preserves Unix permissions (mode bits), ownership (uid/gid),
/// and symlinks. Special nodes (character/block/fifo/socket) are skipped
/// for now — they're produced at first boot by udev / mdev / a tmpfs on
/// `/dev`, so they don't need to live in the on-disk rootfs image.
///
/// `output` is whatever `Write + Seek` device the caller hands us — in the
/// VM-build flow that's a [`crate::disk::PartitionView`] slice of the disk
/// image, but tests pass `Cursor<Vec<u8>>` or a regular file so the writer
/// stays decoupled from the disk-layout machinery.
pub fn write_squashfs_from_staging<W: Write + Seek>(
    staging: &BuildStaging,
    output: &mut W,
) -> Result<SquashfsWriteReport, FilesystemError> {
    let root = staging.path();
    info!(staging = %root.display(), "rootfs: packing staging into squashfs");

    let mut writer = FilesystemWriter::default();
    let mut report = SquashfsWriteReport {
        files: 0,
        directories: 0,
        symlinks: 0,
        skipped_special_nodes: 0,
    };

    // First pass: directories, in pre-order so parents land before children.
    // walkdir already yields parent-before-children by default.
    for entry in WalkDir::new(root).min_depth(1).sort_by_file_name() {
        let entry = entry?;
        // `entry.path()` is always a child of `root` (walkdir guarantee), so
        // `strip_prefix` should never fail — but use `.unwrap_or` instead of
        // `.expect` so clippy::expect_used doesn't fire and the resulting
        // tarball path is still defined under any concievable corruption.
        let rel = entry.path().strip_prefix(root).unwrap_or(entry.path());
        let rel_path = absolute_rel(rel);
        let meta = entry.metadata()?;
        let header = node_header_from_metadata(&meta);

        if meta.file_type().is_dir() {
            writer.push_dir(&rel_path, header)?;
            report.directories += 1;
        } else if meta.file_type().is_symlink() {
            let target = std::fs::read_link(entry.path())?;
            writer.push_symlink(target, &rel_path, header)?;
            report.symlinks += 1;
        } else if meta.file_type().is_file() {
            let file = std::fs::File::open(entry.path())?;
            writer.push_file(file, &rel_path, header)?;
            report.files += 1;
        } else {
            debug!(path = %rel_path.display(), "rootfs: skipping unsupported node");
            report.skipped_special_nodes += 1;
        }
    }

    writer.write(output)?;
    info!(
        files = report.files,
        dirs = report.directories,
        symlinks = report.symlinks,
        skipped = report.skipped_special_nodes,
        "rootfs: squashfs image written",
    );
    Ok(report)
}

fn absolute_rel(rel: &Path) -> PathBuf {
    // backhand wants paths rooted at `/`. WalkDir gives us `rel` without
    // the leading slash; prepend.
    let mut out = PathBuf::from("/");
    out.push(rel);
    out
}

fn node_header_from_metadata(meta: &Metadata) -> NodeHeader {
    NodeHeader {
        permissions: (meta.permissions().mode() & 0o7777) as u16,
        uid: meta.uid(),
        gid: meta.gid(),
        mtime: meta.mtime().try_into().unwrap_or(0),
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use backhand::FilesystemReader;
    use std::io::Cursor;

    fn seed_staging_with_basic_tree() -> BuildStaging {
        let staging = BuildStaging::new().expect("staging");
        let root = staging.path();
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("etc/os-release"), b"NAME=\"Alpine Linux\"\n").unwrap();
        std::fs::write(root.join("usr/bin/hello"), b"#!/bin/sh\necho hi\n").unwrap();
        std::os::unix::fs::symlink("hello", root.join("usr/bin/hi")).expect("symlink");
        staging
    }

    #[test]
    fn round_trip_basic_tree() {
        let staging = seed_staging_with_basic_tree();
        let mut buf: Vec<u8> = Vec::new();
        let mut cursor = Cursor::new(&mut buf);
        let report = write_squashfs_from_staging(&staging, &mut cursor).expect("write");
        assert!(report.files >= 2, "expected files in report: {report:?}");
        assert!(report.symlinks >= 1, "expected symlinks: {report:?}");

        // Mount the produced squashfs and check structure via backhand reader.
        let mut rdr = Cursor::new(&buf);
        let fs = FilesystemReader::from_reader(&mut rdr).expect("read squashfs");
        let nodes: Vec<_> = fs.files().collect();
        // Helper to find a node by fullpath.
        let has = |path: &str| {
            nodes
                .iter()
                .any(|n| n.fullpath.to_string_lossy().as_ref() == path)
        };
        assert!(has("/etc/os-release"), "missing /etc/os-release");
        assert!(has("/usr/bin/hello"), "missing /usr/bin/hello");
        assert!(has("/usr/bin/hi"), "missing /usr/bin/hi (symlink)");
    }

    #[test]
    fn symlinks_preserve_target() {
        let staging = seed_staging_with_basic_tree();
        let mut buf: Vec<u8> = Vec::new();
        write_squashfs_from_staging(&staging, &mut Cursor::new(&mut buf)).expect("write");

        let mut rdr = Cursor::new(&buf);
        let fs = FilesystemReader::from_reader(&mut rdr).expect("read");
        let node = fs
            .files()
            .find(|n| n.fullpath.to_string_lossy() == "/usr/bin/hi")
            .expect("hi symlink");
        match &node.inner {
            backhand::InnerNode::Symlink(sym) => {
                assert_eq!(sym.link.to_string_lossy(), "hello");
            }
            other => panic!("expected symlink, got {other:?}"),
        }
    }

    #[test]
    fn permissions_round_trip() {
        let staging = BuildStaging::new().expect("staging");
        let exec_path = staging.path().join("bin").join("script.sh");
        std::fs::create_dir_all(staging.path().join("bin")).unwrap();
        {
            let mut f = std::fs::File::create(&exec_path).unwrap();
            f.write_all(b"#!/bin/sh\n").unwrap();
            f.set_permissions(std::fs::Permissions::from_mode(0o755))
                .unwrap();
        }

        let mut buf: Vec<u8> = Vec::new();
        write_squashfs_from_staging(&staging, &mut Cursor::new(&mut buf)).expect("write");

        let mut rdr = Cursor::new(&buf);
        let fs = FilesystemReader::from_reader(&mut rdr).expect("read");
        let node = fs
            .files()
            .find(|n| n.fullpath.to_string_lossy() == "/bin/script.sh")
            .expect("script");
        assert_eq!(node.header.permissions & 0o7777, 0o755);
    }
}
