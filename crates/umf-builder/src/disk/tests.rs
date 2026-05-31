//! Unit tests for the `disk` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::introspect::introspect;
use std::fs;
use tempfile::tempdir;
use umf_parser::parse;

/// Kernel-shaped tarball: `boot/vmlinuz-<release>` (content
/// `fake-kernel-image`) + a module under `lib/modules/<release>/`. The
/// bootable build's FROM kernel source.
fn synthetic_kernel_tarball(release: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut builder = tar::Builder::new(&mut bytes);
        builder.mode(tar::HeaderMode::Deterministic);

        let vmlinuz = b"fake-kernel-image";
        let mut h = tar::Header::new_gnu();
        h.set_size(vmlinuz.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        builder
            .append_data(&mut h, format!("boot/vmlinuz-{release}"), &vmlinuz[..])
            .unwrap();

        let module = b"fake-module";
        let mut h = tar::Header::new_gnu();
        h.set_size(module.len() as u64);
        h.set_mode(0o644);
        h.set_cksum();
        builder
            .append_data(
                &mut h,
                format!("lib/modules/{release}/kernel/fs/ext4.ko"),
                &module[..],
            )
            .unwrap();

        builder.finish().unwrap();
    }
    bytes
}

/// Minimal rootfs tarball — a couple of files so ROOTFS layering is
/// observable in the assembled staging tree.
fn synthetic_rootfs_tarball() -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut b = tar::Builder::new(&mut bytes);
        b.mode(tar::HeaderMode::Deterministic);
        for (path, payload) in [
            ("etc/os-release", &b"NAME=\"Alpine Linux\"\n"[..]),
            ("bin/busybox", &b"#fake-busybox-ELF"[..]),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(payload.len() as u64);
            h.set_mode(0o755);
            h.set_cksum();
            b.append_data(&mut h, path, payload).unwrap();
        }
        b.finish().unwrap();
    }
    bytes
}

fn options_with_overrides(dir: &Path, release: &str) -> DiskBuildOptions {
    let kernel = dir.join("fake-kernel.tar");
    fs::write(&kernel, synthetic_kernel_tarball(release)).expect("seed kernel");
    DiskBuildOptions {
        from_kernel_path_override: Some(kernel),
        ..DiskBuildOptions::default()
    }
}

/// Source used by the "minimal" tests below. ENTRYPOINT is a binary path
/// (appliance), so initramfs generation is skipped (no rootfs to feed it).
const VM_SOURCE: &str = "FROM imagilux/kernel-linux:7.0\nLABEL org.imagilux.umf.flavor=systemd-boot\nENTRYPOINT /myapp\n";

#[tokio::test]
async fn rejects_unwired_directive() {
    let dir = tempdir().expect("tempdir");
    let layout = ImageLayout::init(dir.path()).expect("layout");
    let ast = parse("FROM imagilux/kernel-linux:7.0\nADD ./foo /bar\n").expect("parse");
    let err = build_vm(
        &ast,
        &layout,
        None,
        "example.invalid/bootable:unwired",
        &options_with_overrides(dir.path(), "7.0"),
    )
    .await
    .unwrap_err();
    match err {
        DiskBuildError::DirectiveNotWired { directive, .. } => {
            assert_eq!(directive, "ADD")
        }
        other => panic!("expected DirectiveNotWired, got {other:?}"),
    }
}

#[tokio::test]
async fn builds_minimal_bootable_image() {
    let dir = tempdir().expect("tempdir");
    let layout = ImageLayout::init(dir.path()).expect("layout");
    let ast = parse(VM_SOURCE).expect("parse");
    let tag = "example.invalid/bootable:minimal";

    let staging_keep = dir.path().join("kept");
    let opts = DiskBuildOptions {
        staging_keep_path: Some(staging_keep),
        ..options_with_overrides(dir.path(), "7.0")
    };

    let out = build_vm(&ast, &layout, None, tag, &opts)
        .await
        .expect("build_vm");

    // The emitted artifact is a plain OCI image — there is no disk.
    assert!(!out.image.digest.is_empty());

    // It is `type=bootable` and carries the boot manifest.
    let profile = introspect(&layout, tag).expect("introspect");
    assert_eq!(profile.kind, L0Kind::Bootable);
    assert_eq!(
        profile.labels.get(label::ENTRYPOINT).map(String::as_str),
        Some("appliance"),
        "a binary ENTRYPOINT is the appliance shape"
    );
    assert_eq!(
        profile
            .labels
            .get(label::KERNEL_RELEASE)
            .map(String::as_str),
        Some("7.0")
    );
    assert_eq!(
        profile
            .labels
            .get(label::KERNEL_VMLINUZ)
            .map(String::as_str),
        Some("/boot/vmlinuz-7.0")
    );
    assert_eq!(
        profile.labels.get(label::FLAVOR).map(String::as_str),
        Some("systemd-boot")
    );

    // The embedded kernel landed in the image rootfs.
    let kept = out.staging_path.expect("staging persisted");
    assert_eq!(
        fs::read(kept.join("boot/vmlinuz-7.0")).expect("vmlinuz in rootfs"),
        b"fake-kernel-image"
    );
}

#[tokio::test]
async fn rootfs_and_from_kernel_layer_into_shared_staging() {
    let dir = tempdir().expect("tempdir");
    let layout = ImageLayout::init(dir.path()).expect("layout");
    let release = "7.0";
    let ast = parse(
        "FROM imagilux/kernel-linux:7.0\n\
         LABEL org.imagilux.umf.flavor=systemd-boot\n\
         ADD alpine:3.21.0 /\n\
         ENTRYPOINT systemd\n",
    )
    .expect("parse");

    let rootfs_tarball = dir.path().join("rootfs.tar");
    fs::write(&rootfs_tarball, synthetic_rootfs_tarball()).expect("seed rootfs");
    let kernel_tarball = dir.path().join("kernel.tar");
    fs::write(&kernel_tarball, synthetic_kernel_tarball(release)).expect("seed kernel");

    let staging_keep = dir.path().join("kept");
    let opts = DiskBuildOptions {
        rootfs_path_override: Some(rootfs_tarball.clone()),
        from_kernel_path_override: Some(kernel_tarball),
        staging_keep_path: Some(staging_keep),
        ..DiskBuildOptions::default()
    };

    let out = build_vm(
        &ast,
        &layout,
        None,
        "example.invalid/bootable:staging",
        &opts,
    )
    .await
    .expect("build_vm");

    match out.add_sources.as_slice() {
        [crate::resolver::AddProvenance::Override(p)] => {
            assert_eq!(p, &rootfs_tarball)
        }
        other => panic!("expected one AddProvenance::Override, got {other:?}"),
    }
    match out.kernel_source {
        crate::resolver::FromKernelProvenance::Override(_) => {}
        other => panic!("expected FromKernelProvenance::Override, got {other:?}"),
    }
    assert_eq!(out.kernel_layout.release, release);

    // ADD --from userland (L1) + FROM kernel (L2) unioned into one staging tree — the
    // single layer the bootable image ships.
    let kept = out.staging_path.expect("staging persisted");
    assert!(kept.join("etc/os-release").is_file());
    assert!(kept.join(format!("boot/vmlinuz-{release}")).is_file());
    assert!(
        kept.join(format!("lib/modules/{release}/kernel/fs/ext4.ko"))
            .is_file(),
    );
}

#[tokio::test]
async fn initramfs_in_rootfs_when_entrypoint_is_init_system() {
    let dir = tempdir().expect("tempdir");
    let layout = ImageLayout::init(dir.path()).expect("layout");
    let release = "7.0";
    // ENTRYPOINT systemd → initramfs generation runs; the image ships it in
    // /boot and records its path in the boot manifest.
    let ast = parse(
        "FROM imagilux/kernel-linux:7.0\n\
         LABEL org.imagilux.umf.flavor=systemd-boot\n\
         ADD alpine:3.21.0 /\n\
         ENTRYPOINT systemd\n",
    )
    .expect("parse");

    let rootfs_tarball = dir.path().join("rootfs.tar");
    fs::write(&rootfs_tarball, synthetic_rootfs_tarball()).expect("seed rootfs");

    // Kernel tarball with a squashfs module so the initramfs generator has
    // at least one module to bundle.
    let mut kernel_bytes = Vec::new();
    {
        let mut b = tar::Builder::new(&mut kernel_bytes);
        b.mode(tar::HeaderMode::Deterministic);
        for (path, payload) in [
            (format!("boot/vmlinuz-{release}"), &b"fake-kernel"[..]),
            (
                format!("lib/modules/{release}/kernel/fs/squashfs/squashfs.ko"),
                &b"SQFS"[..],
            ),
        ] {
            let mut h = tar::Header::new_gnu();
            h.set_size(payload.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, &path, payload).unwrap();
        }
        b.finish().unwrap();
    }
    let kernel_tarball = dir.path().join("kernel.tar");
    fs::write(&kernel_tarball, &kernel_bytes).expect("seed kernel");

    let tag = "example.invalid/bootable:initramfs";
    let staging_keep = dir.path().join("kept");
    let opts = DiskBuildOptions {
        rootfs_path_override: Some(rootfs_tarball),
        from_kernel_path_override: Some(kernel_tarball),
        staging_keep_path: Some(staging_keep),
        ..DiskBuildOptions::default()
    };

    let out = build_vm(&ast, &layout, None, tag, &opts)
        .await
        .expect("build_vm");

    let report = out.initrd_report.expect("initrd_report present");
    assert_eq!(report.filename, format!("initramfs-{release}.img"));
    assert!(report.modules_count >= 1, "report: {report:?}");

    // The initramfs ships in the image rootfs at /boot/<filename>…
    let kept = out.staging_path.expect("staging persisted");
    let initrd = fs::read(kept.join("boot").join(&report.filename)).expect("initramfs in rootfs");
    assert_eq!(&initrd[..2], &[0x1f, 0x8b], "initramfs not gzip");

    // …and the boot manifest points at it.
    let profile = introspect(&layout, tag).expect("introspect");
    let want_initramfs = format!("/boot/{}", report.filename);
    assert_eq!(
        profile.labels.get(label::INITRAMFS).map(String::as_str),
        Some(want_initramfs.as_str())
    );
    assert_eq!(
        profile.labels.get(label::ENTRYPOINT).map(String::as_str),
        Some("systemd")
    );
}

// ── appliance_init_cmdline (pure helper) ────────────────────────────
fn sp(s: &str) -> umf_core::ast::Spanned<String> {
    umf_core::ast::Spanned::new(s.to_string(), umf_core::ast::Span::new(0, 0))
}

#[test]
fn appliance_cmdline_path_form() {
    // Shell form is a single binary path — never whitespace-split into
    // argv (that would corrupt a path containing spaces, see below).
    assert_eq!(
        appliance_init_cmdline(&EntrypointInit::Path(sp("/myapp"))),
        Some(" init=/myapp".to_string())
    );
}

#[test]
fn appliance_cmdline_path_form_preserves_spaces_in_binary_path() {
    // Regression (#197): a shell-form binary path containing spaces must
    // stay one token — quoted so the kernel cmdline tokenizer keeps it
    // intact — not split into `init=/opt/my -- app/run`.
    assert_eq!(
        appliance_init_cmdline(&EntrypointInit::Path(sp("/opt/my app/run"))),
        Some(" init=\"/opt/my app/run\"".to_string())
    );
}

#[test]
fn appliance_cmdline_exec_form_quotes_whitespace_args() {
    let argv = vec![sp("/usr/sbin/nginx"), sp("-g"), sp("daemon off;")];
    assert_eq!(
        appliance_init_cmdline(&EntrypointInit::Exec(argv)),
        Some(" init=/usr/sbin/nginx -- -g \"daemon off;\"".to_string())
    );
}

#[test]
fn appliance_cmdline_none_for_init_systems_and_none() {
    assert_eq!(appliance_init_cmdline(&EntrypointInit::Systemd), None);
    assert_eq!(appliance_init_cmdline(&EntrypointInit::OpenRc), None);
    assert_eq!(appliance_init_cmdline(&EntrypointInit::None), None);
}
