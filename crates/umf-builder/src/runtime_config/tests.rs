//! Unit tests for the `runtime_config` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use std::path::PathBuf;
use umf_parser::parse;

fn first_stage_from(src: &str) -> umf_core::ast::Stage {
    let ast = parse(src).expect("parse");
    ast.stages.into_iter().next().expect("stage")
}

#[test]
fn hostname_writes_etc_hostname() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nHOSTNAME alpine-vm\n");
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.hostname.as_deref(), Some("alpine-vm"));
    let path = staging.path().join("etc").join("hostname");
    assert_eq!(fs::read_to_string(&path).unwrap(), "alpine-vm\n");
}

#[test]
fn locale_writes_etc_locale_conf() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nLOCALE en_US.UTF-8\n");
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.locale.as_deref(), Some("en_US.UTF-8"));
    let conf = fs::read_to_string(staging.path().join("etc").join("locale.conf")).unwrap();
    assert!(conf.contains("LANG=en_US.UTF-8"));
}

#[test]
fn timezone_creates_localtime_symlink() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nTIMEZONE Europe/Paris\n");
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.timezone.as_deref(), Some("Europe/Paris"));
    let path = staging.path().join("etc").join("localtime");
    let target = fs::read_link(&path).unwrap();
    // Symlink is relative (`../usr/share/zoneinfo/<zone>`) so it
    // resolves inside the image's rootfs regardless of mount setup —
    // standardised in runtime_writer at #80.
    assert_eq!(target, PathBuf::from("../usr/share/zoneinfo/Europe/Paris"));
}

#[test]
fn expose_writes_nftables_with_default_deny() {
    let stage = first_stage_from(
        "FROM imagilux/kernel-linux:7.0\n\
         EXPOSE 22/tcp\n\
         EXPOSE 443/tcp\n\
         EXPOSE 53/udp\n",
    );
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.exposed_ports, 3);

    let nft = fs::read_to_string(
        staging
            .path()
            .join("etc")
            .join("nftables.d")
            .join("umf-expose.nft"),
    )
    .unwrap();
    assert!(nft.contains("policy drop"));
    assert!(nft.contains("tcp dport 22 accept"));
    assert!(nft.contains("tcp dport 443 accept"));
    assert!(nft.contains("udp dport 53 accept"));
    assert!(nft.contains("ct state established,related accept"));

    // The drop-in is actually loaded: nftables.conf flushes + includes it
    // (#235) so the stock nftables.service applies the default-deny rules
    // rather than leaving the fragment orphaned.
    let conf = fs::read_to_string(staging.path().join("etc").join("nftables.conf")).unwrap();
    assert!(conf.contains("flush ruleset"));
    assert!(conf.contains("include \"/etc/nftables.d/*.nft\""));
}

#[test]
fn enable_creates_systemd_wants_symlink_by_default() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nENABLE sshd.service\n");
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.enabled_services, 1);
    assert_eq!(report.init_system, Some(InitSystemKind::Systemd));

    let link = staging
        .path()
        .join("etc/systemd/system/multi-user.target.wants/sshd.service");
    let target = fs::read_link(&link).unwrap();
    assert_eq!(
        target,
        PathBuf::from("/usr/lib/systemd/system/sshd.service")
    );
}

#[test]
fn enable_with_openrc_creates_runlevel_symlink() {
    let stage = first_stage_from(
        "FROM imagilux/kernel-linux:7.0\n\
         ENTRYPOINT openrc\n\
         ENABLE sshd\n",
    );
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.init_system, Some(InitSystemKind::OpenRc));
    let link = staging.path().join("etc/runlevels/default/sshd");
    let target = fs::read_link(&link).unwrap();
    assert_eq!(target, PathBuf::from("/etc/init.d/sshd"));
}

#[test]
fn disable_with_systemd_masks_unit() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nDISABLE getty@tty1.service\n");
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.disabled_services, 1);
    let link = staging.path().join("etc/systemd/system/getty@tty1.service");
    assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("/dev/null"));
}

#[test]
fn entrypoint_none_errors() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nENTRYPOINT none\n");
    let mut staging = BuildStaging::new().expect("staging");
    let err = apply_runtime_config(&stage, &mut staging).unwrap_err();
    assert!(matches!(err, RuntimeConfigError::EntrypointNone));
}

#[test]
fn entrypoint_binary_makes_enable_a_no_op() {
    let stage = first_stage_from(
        "FROM imagilux/kernel-linux:7.0\n\
         ENTRYPOINT /myapp\n\
         ENABLE sshd.service\n",
    );
    let mut staging = BuildStaging::new().expect("staging");
    let report = apply_runtime_config(&stage, &mut staging).expect("apply");
    assert_eq!(report.init_system, Some(InitSystemKind::Binary));
    assert_eq!(report.enabled_services, 0);
}

#[test]
fn expose_also_enables_nftables_service() {
    let stage = first_stage_from("FROM imagilux/kernel-linux:7.0\nEXPOSE 80/tcp\n");
    let mut staging = BuildStaging::new().expect("staging");
    apply_runtime_config(&stage, &mut staging).expect("apply");
    let link = staging
        .path()
        .join("etc/systemd/system/multi-user.target.wants/nftables.service");
    assert!(link.is_symlink(), "nftables service not enabled");
}
