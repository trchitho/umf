//! Low-level disk-format layer: GPT table, ESP (FAT32) population, ROOTFS
//! partition write, and the [`PartitionView`] windowed Read/Write/Seek
//! adapter that lets [`fatfs`] and the squashfs writer see a partition slice
//! of the disk file as a standalone device starting at offset 0.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions};
use gpt::mbr::ProtectiveMBR;
use gpt::{GptConfig, partition_types};
use tracing::{debug, info};
use umf_core::architecture::Architecture;

use crate::kernel::KernelLayout;
use crate::resolver::BootloaderArtifact;
use umf_oci::staging::BuildStaging;

use super::{DiskBuildError, DiskBuildOptions, LOGICAL_BLOCK_SIZE};

// ── Constants ───────────────────────────────────────────────────────────────

/// Reserved sectors per GPT header + partition table (in 512-byte LBAs).
/// The on-disk GPT spec uses LBA 0 for the protective MBR, LBA 1 for the
/// primary header, LBA 2..=33 for the primary entry array, and the same
/// shape mirrored at end-of-disk for the backup. 34 LBAs ≈ 17 KiB per side.
const GPT_RESERVED_LBA: u64 = 34;

/// Minimum disk-too-small threshold for the ROOTFS partition. Set just
/// large enough to fit a SquashFS header + a small rootfs (~32 MiB).
const DEFAULT_ROOTFS_MIN_SIZE_BYTES: u64 = 32 * 1024 * 1024;

/// FAT volume label written into the ESP. FAT32 volume labels are
/// exactly 11 bytes (padded with spaces) — adjusting requires an
/// equally-long replacement.
const ESP_VOLUME_LABEL: &[u8; 11] = b"UMF-ESP    ";

/// systemd-boot entry filename UMF emits under `<ESP>/loader/entries/`.
/// `loader.conf`'s `default` key references this name (minus the `.conf`
/// suffix).
const LOADER_ENTRY_NAME: &str = "umf.conf";

// ── Disk plan ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
pub(super) struct DiskPlan {
    pub(super) disk_size_bytes: u64,
    pub(super) esp_size_bytes: u64,
    /// Minimum reasonable ROOTFS size — used for the disk-too-small check
    /// when we're about to allocate a second partition. Set just large
    /// enough to fit a SquashFS header + a small rootfs (~32 MiB).
    rootfs_min_size_bytes: u64,
}

pub(super) fn compute_disk_plan(options: &DiskBuildOptions) -> Result<DiskPlan, DiskBuildError> {
    let required = options.esp_size_bytes + 2 * GPT_RESERVED_LBA * LOGICAL_BLOCK_SIZE;
    if options.disk_size_bytes < required {
        return Err(DiskBuildError::DiskTooSmall {
            disk: options.disk_size_bytes,
            required,
        });
    }
    Ok(DiskPlan {
        disk_size_bytes: options.disk_size_bytes,
        esp_size_bytes: options.esp_size_bytes,
        rootfs_min_size_bytes: DEFAULT_ROOTFS_MIN_SIZE_BYTES,
    })
}

// ── GPT emission ────────────────────────────────────────────────────────────

/// Where each partition ended up after [`write_gpt`].
#[derive(Debug, Clone, Copy)]
pub(super) struct PartitionLayout {
    pub(super) esp_first_lba: u64,
    pub(super) esp_size_lba: u64,
    pub(super) rootfs_first_lba: Option<u64>,
    pub(super) rootfs_size_lba: Option<u64>,
}

/// Create the disk file with the requested sparse length and lay down a
/// protective MBR (LBA 0), GPT primary header + table, ESP, and (when
/// `with_rootfs` is true) a ROOTFS partition filling the remaining space
/// up to the GPT backup. The `gpt` crate handles backup-header placement
/// at end-of-disk.
pub(super) fn write_gpt(
    disk_path: &Path,
    plan: &DiskPlan,
    with_rootfs: bool,
) -> Result<PartitionLayout, DiskBuildError> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(disk_path)?;
    file.set_len(plan.disk_size_bytes)?;

    // Protective MBR at LBA 0. Without this, every BIOS-aware tool — and most
    // UEFI firmware — refuses to recognise the disk as GPT. The PMBR spans
    // (total_lba - 1) sectors after itself, capped at u32::MAX.
    let total_lba = plan.disk_size_bytes / LOGICAL_BLOCK_SIZE;
    let mbr_size_lba = u32::try_from(total_lba.saturating_sub(1)).unwrap_or(u32::MAX);
    let mbr = ProtectiveMBR::with_lb_size(mbr_size_lba);
    mbr.overwrite_lba0(&mut file)?;

    // Hand the file to the gpt crate by value — `write()` returns it back.
    let mut disk = GptConfig::new()
        .writable(true)
        .change_partition_count(true)
        .create_from_device(file, None)?;

    let esp_id = disk.add_partition("ESP", plan.esp_size_bytes, partition_types::EFI, 0, None)?;
    let esp = disk
        .partitions()
        .get(&esp_id)
        .ok_or_else(|| io::Error::other("gpt crate did not record the ESP it just added"))?
        .clone();
    let esp_first_lba = esp.first_lba;
    let esp_size_lba = esp.last_lba - esp.first_lba + 1;
    debug!(
        first_lba = esp_first_lba,
        size_lba = esp_size_lba,
        "ESP placed by GPT allocator",
    );

    let (rootfs_first_lba, rootfs_size_lba) = if with_rootfs {
        // Use whatever the GPT allocator says is free after the ESP, minus
        // the 33-sector cushion the backup needs at end-of-disk. The crate's
        // `find_free_sectors` reports `(start, length_in_lba)` tuples sorted
        // by `start`; take the largest after the ESP.
        let free = disk.find_free_sectors();
        let largest =
            free.into_iter()
                .max_by_key(|(_, len)| *len)
                .ok_or(DiskBuildError::DiskTooSmall {
                    disk: plan.disk_size_bytes,
                    required: plan.esp_size_bytes + plan.rootfs_min_size_bytes,
                })?;
        let rootfs_bytes = largest.1 * LOGICAL_BLOCK_SIZE;
        if rootfs_bytes < plan.rootfs_min_size_bytes {
            return Err(DiskBuildError::DiskTooSmall {
                disk: plan.disk_size_bytes,
                required: plan.esp_size_bytes + plan.rootfs_min_size_bytes,
            });
        }
        let rootfs_id =
            disk.add_partition("ROOTFS", rootfs_bytes, partition_types::LINUX_FS, 0, None)?;
        let rootfs = disk
            .partitions()
            .get(&rootfs_id)
            .ok_or_else(|| io::Error::other("gpt crate did not record the ROOTFS partition"))?
            .clone();
        debug!(
            first_lba = rootfs.first_lba,
            size_lba = rootfs.last_lba - rootfs.first_lba + 1,
            "ROOTFS placed by GPT allocator",
        );
        (
            Some(rootfs.first_lba),
            Some(rootfs.last_lba - rootfs.first_lba + 1),
        )
    } else {
        (None, None)
    };

    disk.write()?;
    Ok(PartitionLayout {
        esp_first_lba,
        esp_size_lba,
        rootfs_first_lba,
        rootfs_size_lba,
    })
}

// ── ESP install ─────────────────────────────────────────────────────────────

/// Format the ESP as FAT32 and populate it: install the bootloader at
/// the architecture's UEFI fallback path (`/EFI/BOOT/BOOTX64.EFI` for
/// x86_64, `/EFI/BOOT/BOOTAA64.EFI` for aarch64), copy
/// `vmlinuz-<release>` from the staging tree into the ESP root, write
/// the initramfs alongside it (when supplied), and emit the systemd-boot
/// `loader/loader.conf` + `loader/entries/umf.conf` so the firmware
/// boots the staged kernel referencing the initrd.
// A flat list of ESP-layout inputs (disk geometry + the three boot-entry
// payloads). Grouping them into a struct would add indirection without
// improving clarity for this single internal caller.
#[allow(clippy::too_many_arguments)]
pub(super) fn populate_esp(
    disk_path: &Path,
    esp_start_bytes: u64,
    esp_size_bytes: u64,
    bootloader: Option<&BootloaderArtifact>,
    kernel: &KernelLayout,
    initrd: Option<(&[u8], &str)>,
    architecture: Architecture,
    // Extra kernel-cmdline tokens appended verbatim to the boot entry's
    // `options` line. Empty for init-system (VM) builds; for a unikernel
    // (binary ENTRYPOINT) it carries ` init=<binary> [-- args]` so the
    // kernel execs the binary as PID 1. Caller-built; see
    // `super::unikernel_init_cmdline`.
    extra_cmdline: &str,
) -> Result<(), DiskBuildError> {
    let file = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let mut view = PartitionView::new(file, esp_start_bytes, esp_size_bytes);
    view.seek(SeekFrom::Start(0))?;
    fatfs::format_volume(
        &mut view,
        FormatVolumeOptions::new()
            .fat_type(FatType::Fat32)
            .volume_label(*ESP_VOLUME_LABEL),
    )?;
    view.seek(SeekFrom::Start(0))?;

    let fs = FileSystem::new(view, FsOptions::new())?;

    // The kernel command line is shared by both packaging paths: it's the
    // `options` line of the classic loader entry, and the `.cmdline` section
    // baked into the UKI.
    let cmdline = boot_cmdline(extra_cmdline);

    {
        let root = fs.root_dir();
        let efi = root.create_dir("EFI")?;
        let boot = efi.create_dir("BOOT")?;
        let fallback = architecture.uefi_fallback_filename();

        match bootloader {
            // ── UKI (BOOTLOADER none): no bootloader. Wrap the kernel +
            //    initramfs + cmdline in a single systemd-stub `.efi` the
            //    firmware boots directly from the ESP fallback path. ──
            None => {
                let uki = super::uki::build_uki(
                    &kernel.vmlinuz,
                    initrd.map(|(b, _)| b),
                    &cmdline,
                    &kernel.release,
                )?;
                let mut bootx = boot.create_file(fallback)?;
                bootx.write_all(&uki)?;
                bootx.flush()?;
                // No loader/ tree and no loose vmlinuz/initrd — the UKI is
                // self-contained.
            }

            // ── Classic (BOOTLOADER systemd-boot/grub): install the
            //    bootloader on the ESP; it loads a loose kernel + initrd via
            //    a loader entry. ──
            Some(artifact) => {
                let mut bootx = boot.create_file(fallback)?;
                bootx.write_all(&artifact.bytes)?;
                bootx.flush()?;

                let loader_dir = root.create_dir("loader")?;
                let mut loader_conf = loader_dir.create_file("loader.conf")?;
                loader_conf.write_all(DEFAULT_LOADER_CONF.as_bytes())?;
                loader_conf.flush()?;

                let vmlinuz_name = kernel
                    .vmlinuz
                    .file_name()
                    .ok_or_else(|| io::Error::other("kernel vmlinuz path has no filename"))?
                    .to_string_lossy()
                    .into_owned();

                let mut src = std::fs::File::open(&kernel.vmlinuz)?;
                let mut dst = root.create_file(&vmlinuz_name)?;
                std::io::copy(&mut src, &mut dst)?;
                dst.flush()?;

                let initrd_line = if let Some((initrd_bytes, initrd_name)) = initrd {
                    let mut initrd_dst = root.create_file(initrd_name)?;
                    initrd_dst.write_all(initrd_bytes)?;
                    initrd_dst.flush()?;
                    format!("initrd /{initrd_name}\n")
                } else {
                    String::new()
                };

                let entries_dir = loader_dir.create_dir("entries")?;
                let mut entry = entries_dir.create_file(LOADER_ENTRY_NAME)?;
                let entry_body = format!(
                    "title UMF\nversion {release}\nlinux /{vmlinuz}\n{initrd_line}options {cmdline}\n",
                    release = kernel.release,
                    vmlinuz = vmlinuz_name,
                );
                entry.write_all(entry_body.as_bytes())?;
                entry.flush()?;
            }
        }
    }
    fs.unmount()?;
    Ok(())
}

/// The kernel command line shared by the classic loader entry and the UKI.
/// `extra_cmdline` carries the ` init=<binary> [-- args]` fragment for a
/// binary ENTRYPOINT (empty for init-system builds).
fn boot_cmdline(extra_cmdline: &str) -> String {
    format!("root=/dev/vda2 rootfstype=squashfs ro console=ttyS0,115200n8{extra_cmdline}")
}

/// `loader/loader.conf` — pick the UMF entry by default with a short
/// countdown. Every VM build emits exactly one boot entry (the kernel from
/// FROM), so the always-with-entry form is the only variant we need.
const DEFAULT_LOADER_CONF: &str = "\
# loader.conf — installed by UMF builder.
default umf
timeout 3
console-mode max
";

// ── ROOTFS partition write ──────────────────────────────────────────────────

pub(super) fn write_rootfs_partition(
    disk_path: &Path,
    partition_start: u64,
    partition_size: u64,
    staging: &BuildStaging,
) -> Result<(), DiskBuildError> {
    let file = OpenOptions::new().read(true).write(true).open(disk_path)?;
    let mut view = PartitionView::new(file, partition_start, partition_size);
    view.seek(SeekFrom::Start(0))?;
    let report = crate::filesystem::write_squashfs_from_staging(staging, &mut view)?;
    info!(
        files = report.files,
        dirs = report.directories,
        symlinks = report.symlinks,
        skipped = report.skipped_special_nodes,
        "ROOTFS partition populated (squashfs)",
    );
    Ok(())
}

// ── PartitionView (Read + Write + Seek over an ESP slice of the disk) ───────

/// A windowed view of a disk file restricted to one partition.
///
/// Translates relative offsets into absolute file offsets so [`fatfs`] can
/// format and populate the partition while seeing the partition's start as
/// offset 0 and its length as the device size. The view owns the underlying
/// `File`; once dropped, the file handle is closed.
pub(crate) struct PartitionView {
    file: File,
    start_bytes: u64,
    length_bytes: u64,
    pos_bytes: u64,
}

impl PartitionView {
    pub(crate) fn new(file: File, start_bytes: u64, length_bytes: u64) -> Self {
        Self {
            file,
            start_bytes,
            length_bytes,
            pos_bytes: 0,
        }
    }

    fn remaining(&self) -> u64 {
        self.length_bytes.saturating_sub(self.pos_bytes)
    }
}

impl Read for PartitionView {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = self.remaining().min(buf.len() as u64) as usize;
        if max == 0 {
            return Ok(0);
        }
        self.file
            .seek(SeekFrom::Start(self.start_bytes + self.pos_bytes))?;
        let n = self.file.read(&mut buf[..max])?;
        self.pos_bytes += n as u64;
        Ok(n)
    }
}

impl Write for PartitionView {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let max = self.remaining().min(buf.len() as u64) as usize;
        if max == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "ESP partition full",
            ));
        }
        self.file
            .seek(SeekFrom::Start(self.start_bytes + self.pos_bytes))?;
        let n = self.file.write(&buf[..max])?;
        self.pos_bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl Seek for PartitionView {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let new_pos = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(d) => self.length_bytes as i64 + d,
            SeekFrom::Current(d) => self.pos_bytes as i64 + d,
        };
        if new_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "negative seek in PartitionView",
            ));
        }
        self.pos_bytes = new_pos as u64;
        Ok(self.pos_bytes)
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn partition_view_round_trips_within_bounds() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("dev.img");
        {
            let f = File::create(&path).expect("create");
            f.set_len(1024).expect("set_len");
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("reopen");
        let mut view = PartitionView::new(file, 256, 256);
        view.write_all(b"hello world").expect("write");
        view.seek(SeekFrom::Start(0)).expect("rewind");
        let mut buf = vec![0u8; 11];
        view.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"hello world");

        let raw = fs::read(&path).expect("read raw");
        assert_eq!(&raw[256..267], b"hello world");
        // Bytes outside the view's window remain zero.
        assert!(raw[..256].iter().all(|&b| b == 0));
    }

    #[test]
    fn partition_view_refuses_writes_past_end() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("dev.img");
        {
            let f = File::create(&path).expect("create");
            f.set_len(64).expect("set_len");
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .expect("reopen");
        let mut view = PartitionView::new(file, 0, 16);
        view.write_all(b"sixteen-bytes!!!").expect("write 16");
        let err = view.write(b"X").unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);
    }
}
