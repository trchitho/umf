//! Unit tests for the `runtime_writer` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use tempfile::TempDir;

#[test]
fn hostname_writes_etc_hostname_with_trailing_newline() {
    let dir = TempDir::new().expect("tempdir");
    write_hostname(dir.path(), "myhost").expect("write");
    let body = fs::read_to_string(dir.path().join("etc/hostname")).expect("read");
    assert_eq!(body, "myhost\n");
}

#[test]
fn locale_writes_lang_line() {
    let dir = TempDir::new().expect("tempdir");
    write_locale(dir.path(), "fr_FR.UTF-8").expect("write");
    let body = fs::read_to_string(dir.path().join("etc/locale.conf")).expect("read");
    assert_eq!(body, "LANG=fr_FR.UTF-8\n");
}

#[test]
fn timezone_writes_symlink_and_zone_file() {
    let dir = TempDir::new().expect("tempdir");
    write_timezone(dir.path(), "Europe/Paris").expect("write");
    let zone_text = fs::read_to_string(dir.path().join("etc/timezone")).expect("read");
    assert_eq!(zone_text, "Europe/Paris\n");
    let link_target = fs::read_link(dir.path().join("etc/localtime")).expect("readlink localtime");
    assert_eq!(
        link_target.to_string_lossy(),
        "../usr/share/zoneinfo/Europe/Paris"
    );
}

#[test]
fn timezone_is_idempotent() {
    let dir = TempDir::new().expect("tempdir");
    write_timezone(dir.path(), "UTC").expect("write first");
    write_timezone(dir.path(), "Asia/Tokyo").expect("write second");
    let link_target = fs::read_link(dir.path().join("etc/localtime")).expect("readlink localtime");
    assert_eq!(
        link_target.to_string_lossy(),
        "../usr/share/zoneinfo/Asia/Tokyo"
    );
}

#[test]
fn enable_systemd_writes_wants_symlink() {
    let dir = TempDir::new().expect("tempdir");
    write_enable_link(dir.path(), InitSystem::Systemd, "nginx.service").expect("write");
    let link = dir
        .path()
        .join("etc/systemd/system/multi-user.target.wants/nginx.service");
    let target = fs::read_link(&link).expect("readlink");
    assert_eq!(
        target.to_string_lossy(),
        "/usr/lib/systemd/system/nginx.service"
    );
}

#[test]
fn enable_openrc_writes_runlevel_symlink() {
    let dir = TempDir::new().expect("tempdir");
    write_enable_link(dir.path(), InitSystem::OpenRc, "crond").expect("write");
    let link = dir.path().join("etc/runlevels/default/crond");
    let target = fs::read_link(&link).expect("readlink");
    assert_eq!(target.to_string_lossy(), "/etc/init.d/crond");
}

#[test]
fn enable_is_idempotent() {
    let dir = TempDir::new().expect("tempdir");
    write_enable_link(dir.path(), InitSystem::Systemd, "x.service").expect("first");
    write_enable_link(dir.path(), InitSystem::Systemd, "x.service").expect("second");
    // Should not error — re-running is fine.
}

#[test]
fn systemd_mask_uses_dev_null() {
    let dir = TempDir::new().expect("tempdir");
    write_systemd_mask(dir.path(), "unwanted.service").expect("write");
    let link = dir.path().join("etc/systemd/system/unwanted.service");
    let target = fs::read_link(&link).expect("readlink");
    assert_eq!(target.to_string_lossy(), "/dev/null");
}

#[test]
fn oci_whiteout_writes_dotwh_marker() {
    let dir = TempDir::new().expect("tempdir");
    write_oci_whiteout(dir.path(), "/etc/runlevels/default/unwanted").expect("write");
    assert!(
        dir.path()
            .join("etc/runlevels/default/.wh.unwanted")
            .exists()
    );
}

#[test]
fn oci_whiteout_strips_leading_slash() {
    let dir = TempDir::new().expect("tempdir");
    write_oci_whiteout(dir.path(), "/etc/foo").expect("absolute");
    assert!(dir.path().join("etc/.wh.foo").exists());

    write_oci_whiteout(dir.path(), "var/lib/bar").expect("relative");
    assert!(dir.path().join("var/lib/.wh.bar").exists());
}
