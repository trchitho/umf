//! Build staging directory: the in-progress L1+ union of a VM build.
//!
//! Round 3. A [`BuildStaging`] owns a tempdir into which every layer above
//! L0 — ROOTFS first, then KERNEL files, then INITRD, then RUN-step diffs,
//! then runtime-config writes — accumulates files. When the build finishes,
//! the disk-emission step (#17) copies the resulting tree into the VM disk
//! image's ROOTFS partition.
//!
//! The tempdir is dropped automatically when the [`BuildStaging`] goes out
//! of scope; partial builds leave nothing behind.
//!
//! This module only exposes the staging container plus low-level helpers
//! for adding content. The directive-specific logic (resolve ROOTFS,
//! install KERNEL modules into `/lib/modules`, …) lives next to the
//! resolver that produces the source bytes — see
//! [`crate::resolver::resolve_rootfs`] for the ROOTFS path.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use tempfile::TempDir;
use thiserror::Error;
use tracing::debug;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by [`BuildStaging`] operations.
#[derive(Debug, Error)]
pub enum StagingError {
    /// Tar archive unpacking failed (corrupt tar, bad permissions, …).
    #[error("unpacking tar: {0}")]
    Unpack(#[source] io::Error),

    /// I/O error opening or reading a tarball source path.
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
}

// ── BuildStaging ────────────────────────────────────────────────────────────

/// Owned tempdir representing the in-progress L1+ tree of a VM build.
///
/// Construct with [`Self::new`]; the underlying tempdir is created lazily
/// on first call so building VMs that don't end up needing any L1+ content
/// don't pay the cost of `mkdtemp` + `rm -rf`.
#[derive(Debug)]
pub struct BuildStaging {
    dir: TempDir,
}

impl BuildStaging {
    /// Create an empty staging directory in the system temp dir.
    pub fn new() -> Result<Self, StagingError> {
        let dir = TempDir::with_prefix("umf-staging-")?;
        debug!(path = %dir.path().display(), "staging directory created");
        Ok(Self { dir })
    }

    /// Filesystem path the staging tree lives at. Stable across the
    /// staging's lifetime.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Persist the staging directory by detaching it from the
    /// auto-cleanup, returning its path. The caller becomes responsible for
    /// removing it — primarily useful for inspection during debugging or
    /// for handing the path to a follow-up tool that consumes the tree.
    pub fn into_path(self) -> PathBuf {
        self.dir.keep()
    }

    /// Unpack a (possibly gzipped) tar archive sitting at `tarball_path`
    /// into the staging tree.
    ///
    /// Detects gzip by checking for the magic bytes and transparently
    /// decompresses on the fly. Used for ROOTFS minirootfs tarballs from
    /// upstream distros + registry-cached rootfs artifacts.
    pub fn unpack_tarball(&mut self, tarball_path: &Path) -> Result<(), StagingError> {
        let file = File::open(tarball_path)?;
        self.unpack_tar_stream(file)
    }

    /// Unpack a (possibly gzipped) tar archive from an in-memory byte slice.
    /// Useful for tests that don't want to round-trip through a file.
    pub fn unpack_tar_bytes(&mut self, bytes: &[u8]) -> Result<(), StagingError> {
        self.unpack_tar_stream(bytes)
    }

    fn unpack_tar_stream<R: Read>(&self, source: R) -> Result<(), StagingError> {
        // Peek the first two bytes via a small buffered wrapper so we can
        // dispatch to GzDecoder when the archive is gzipped.
        let mut reader = std::io::BufReader::new(source);
        let mut peek = [0u8; 2];
        let peeked = read_exact_or_eof(&mut reader, &mut peek)?;
        let gzipped = peeked == 2 && peek == [0x1f, 0x8b];

        // We can't easily put the peeked bytes back into the BufReader — work
        // around that by chaining a cursor over the peek with the rest of the
        // reader.
        let combined = std::io::Read::chain(&peek[..peeked], reader);

        if gzipped {
            let decoder = GzDecoder::new(combined);
            self.unpack_tar_into_staging(decoder)
        } else {
            self.unpack_tar_into_staging(combined)
        }
    }

    fn unpack_tar_into_staging<R: Read>(&self, source: R) -> Result<(), StagingError> {
        let mut archive = tar::Archive::new(source);
        // `set_preserve_permissions(true)` keeps mode bits — **including
        // setuid/setgid** — because a bootable rootfs legitimately needs them
        // (`su`, `sudo`, `ping`, …). A consequence: a malicious ROOTFS artifact
        // can introduce SUID-root binaries into the image. That is supply-chain
        // trust in the ROOTFS reference, mitigated by the OCI digest model
        // (pull verifies content against the digest), not a traversal flaw —
        // `unpack` itself is traversal-safe (`tar` canonicalizes each entry's
        // parent, refusing `..`/absolute/symlink escapes). xattrs are dropped.
        archive.set_preserve_permissions(true);
        archive.set_unpack_xattrs(false);
        archive
            .unpack(self.dir.path())
            .map_err(StagingError::Unpack)
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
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

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write as _;

    fn build_tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            builder.mode(tar::HeaderMode::Deterministic);
            for (path, content) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_size(content.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append_data(&mut header, path, *content).unwrap();
            }
            builder.finish().unwrap();
        }
        tar_bytes
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut encoder = GzEncoder::new(&mut out, Compression::fast());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap();
        out
    }

    #[test]
    fn unpack_plain_tar() {
        let tar_bytes = build_tar(&[
            ("etc/os-release", b"NAME=\"Alpine Linux\"\n"),
            ("bin/sh", b"#!shebang\n"),
        ]);
        let mut staging = BuildStaging::new().expect("new");
        staging.unpack_tar_bytes(&tar_bytes).expect("unpack");

        let os_release = staging.path().join("etc/os-release");
        let content = std::fs::read(os_release).expect("read");
        assert!(content.starts_with(b"NAME=\"Alpine"));
        assert!(staging.path().join("bin/sh").is_file());
    }

    #[test]
    fn unpack_gzipped_tar() {
        let tar_bytes = build_tar(&[("hello", b"world")]);
        let gz_bytes = gzip(&tar_bytes);

        let mut staging = BuildStaging::new().expect("new");
        staging.unpack_tar_bytes(&gz_bytes).expect("unpack gzip");

        let content = std::fs::read(staging.path().join("hello")).expect("read");
        assert_eq!(content, b"world");
    }

    #[test]
    fn unpack_from_file_path() {
        let tar_bytes = build_tar(&[("README", b"hi")]);
        let scratch = tempfile::tempdir().expect("scratch");
        let path = scratch.path().join("test.tar");
        std::fs::write(&path, &tar_bytes).expect("seed");

        let mut staging = BuildStaging::new().expect("new");
        staging.unpack_tarball(&path).expect("unpack");
        assert_eq!(
            std::fs::read(staging.path().join("README")).expect("read"),
            b"hi"
        );
    }

    #[test]
    fn into_path_persists_tree_until_caller_removes_it() {
        let tar_bytes = build_tar(&[("a", b"1")]);
        let mut staging = BuildStaging::new().expect("new");
        staging.unpack_tar_bytes(&tar_bytes).expect("unpack");
        let path = staging.into_path();
        assert!(path.join("a").is_file());
        std::fs::remove_dir_all(&path).expect("manual cleanup");
    }
}
