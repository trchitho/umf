//! Runtime-config directive emission — populate staging with
//! `/etc/hostname`, `/etc/locale.conf`, `/etc/localtime`, nftables rules,
//! and init-system service symlinks.
//!
//! Round 3, issue #19. These directives diverge from Docker's
//! metadata-only semantics — EXPOSE for instance generates real nftables
//! firewall rules (default-deny posture), not just label metadata. The
//! emission target is always the staging tree (which #17 then packs into
//! the on-disk ROOTFS partition).
//!
//! Init-system selection comes from the `ENTRYPOINT` directive:
//!
//! * `systemd` (default) — units enabled via
//!   `/etc/systemd/system/multi-user.target.wants/<unit>` symlinks; nftables
//!   service is `nftables.service`.
//! * `openrc` — services enabled via `/etc/runlevels/default/<service>`
//!   symlinks; nftables service is `/etc/init.d/nftables`.
//! * binary path / exec form — direct binary execution (unikernel target).
//!   Service enable/disable has no effect (warn and continue).
//! * `none` — invalid for the VM target (the kernel needs *something* to
//!   exec as PID 1).

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing::{debug, info, warn};
use umf_core::ast::{Directive, EntrypointInit, ExposeProtocol, Stage};
use umf_core::types::{ServiceUnitName, UnitSuffix};

use umf_oci::staging::BuildStaging;

// ── Errors ──────────────────────────────────────────────────────────────────

/// Errors produced by [`apply_runtime_config`].
#[derive(Debug, Error)]
pub enum RuntimeConfigError {
    /// `ENTRYPOINT none` was declared on a VM build — the kernel needs an
    /// init binary, even a stub one. The container target accepts `none`
    /// (the runtime supplies PID 1); the VM target doesn't.
    #[error("ENTRYPOINT none is not valid for the VM target (no PID 1)")]
    EntrypointNone,

    /// Underlying I/O error.
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
}

// ── Result ──────────────────────────────────────────────────────────────────

/// Summary of what was written into staging.
#[derive(Debug, Clone, Default)]
pub struct RuntimeConfigReport {
    /// Init system selected (per `ENTRYPOINT`).
    pub init_system: Option<InitSystemKind>,
    /// `HOSTNAME` value if a `/etc/hostname` was written.
    pub hostname: Option<String>,
    /// `LOCALE` value if a `/etc/locale.conf` was written.
    pub locale: Option<String>,
    /// `TIMEZONE` value if a `/etc/localtime` symlink was written.
    pub timezone: Option<String>,
    /// Number of `EXPOSE` directives that became nftables ACCEPT rules.
    pub exposed_ports: usize,
    /// Number of `ENABLE` directives that became service symlinks.
    pub enabled_services: usize,
    /// Number of `DISABLE` directives that became service-mask symlinks.
    pub disabled_services: usize,
}

/// Init system the directives target — derived from `ENTRYPOINT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitSystemKind {
    /// `ENTRYPOINT systemd` (or absent — spec default).
    Systemd,
    /// `ENTRYPOINT openrc`.
    OpenRc,
    /// Binary-form ENTRYPOINT (unikernel): no init; service enable/disable
    /// is a no-op.
    Binary,
}

// ── Public entry ────────────────────────────────────────────────────────────

/// Apply every runtime-config directive in `stage` to the `staging` tree.
///
/// Order is fixed (and idempotent): identity → init → static config (host,
/// locale, tz) → firewall (EXPOSE) → service hooks (ENABLE / DISABLE).
/// Each writer is a no-op when its directive is absent.
pub fn apply_runtime_config(
    stage: &Stage,
    staging: &mut BuildStaging,
) -> Result<RuntimeConfigReport, RuntimeConfigError> {
    let init_system = pick_init_system(stage)?;
    let mut report = RuntimeConfigReport {
        init_system,
        ..RuntimeConfigReport::default()
    };

    let root = staging.path().to_path_buf();
    info!(?init_system, "runtime config: applying directives");

    for directive in &stage.directives {
        match directive {
            Directive::Hostname(h) => {
                let value = h.hostname.value.as_str().to_string();
                write_hostname(&root, &value)?;
                debug!(hostname = %value, "wrote /etc/hostname");
                report.hostname = Some(value);
            }
            Directive::Locale(l) => {
                let value = l.locale.value.as_str().to_string();
                write_locale_conf(&root, &value)?;
                debug!(locale = %value, "wrote /etc/locale.conf");
                report.locale = Some(value);
            }
            Directive::Timezone(t) => {
                let value = t.timezone.value.as_str().to_string();
                write_localtime_symlink(&root, &value)?;
                debug!(timezone = %value, "wrote /etc/localtime symlink");
                report.timezone = Some(value);
            }
            _ => {}
        }
    }

    // Firewall: collect all EXPOSE directives, emit one nftables file.
    let exposes: Vec<(u16, ExposeProtocol)> = stage
        .directives
        .iter()
        .filter_map(|d| {
            if let Directive::Expose(e) = d {
                Some((e.port, e.protocol))
            } else {
                None
            }
        })
        .collect();
    if !exposes.is_empty() {
        write_nftables(&root, &exposes)?;
        debug!(count = exposes.len(), "wrote nftables EXPOSE ruleset");
        report.exposed_ports = exposes.len();
        if matches!(
            init_system,
            Some(InitSystemKind::Systemd | InitSystemKind::OpenRc)
        ) {
            // Hardcoded valid name; the parser would catch any typo at compile time
            // of the builder, not at runtime.
            #[allow(clippy::expect_used)]
            let nftables =
                ServiceUnitName::new("nftables").expect("`nftables` is a valid bare unit name");
            enable_service(&root, init_system, &nftables)?;
        }
    }

    // ENABLE / DISABLE: only meaningful with a real init system.
    for directive in &stage.directives {
        match directive {
            Directive::Enable(e) => {
                if enable_service(&root, init_system, &e.service.value)? {
                    report.enabled_services += 1;
                } else {
                    warn!(
                        service = %e.service.value,
                        "ENABLE has no effect with the selected ENTRYPOINT",
                    );
                }
            }
            Directive::Disable(d) => {
                if disable_service(&root, init_system, &d.service.value)? {
                    report.disabled_services += 1;
                } else {
                    warn!(
                        service = %d.service.value,
                        "DISABLE has no effect with the selected ENTRYPOINT",
                    );
                }
            }
            _ => {}
        }
    }

    Ok(report)
}

// ── Internals ───────────────────────────────────────────────────────────────

fn pick_init_system(stage: &Stage) -> Result<Option<InitSystemKind>, RuntimeConfigError> {
    for directive in &stage.directives {
        if let Directive::Entrypoint(ep) = directive {
            return Ok(Some(match &ep.init {
                EntrypointInit::Systemd => InitSystemKind::Systemd,
                EntrypointInit::OpenRc => InitSystemKind::OpenRc,
                EntrypointInit::Path(_) | EntrypointInit::Exec(_) => InitSystemKind::Binary,
                EntrypointInit::None => return Err(RuntimeConfigError::EntrypointNone),
            }));
        }
    }
    // Spec default for the VM target.
    Ok(Some(InitSystemKind::Systemd))
}

fn write_hostname(root: &Path, value: &str) -> Result<(), RuntimeConfigError> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let mut f = fs::File::create(etc.join("hostname"))?;
    writeln!(f, "{value}")?;
    Ok(())
}

fn write_locale_conf(root: &Path, value: &str) -> Result<(), RuntimeConfigError> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let mut f = fs::File::create(etc.join("locale.conf"))?;
    writeln!(f, "LANG={value}")?;
    Ok(())
}

fn write_localtime_symlink(root: &Path, zone: &str) -> Result<(), RuntimeConfigError> {
    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let localtime = etc.join("localtime");
    if localtime.exists() || localtime.is_symlink() {
        fs::remove_file(&localtime)?;
    }
    let target = PathBuf::from("/usr/share/zoneinfo").join(zone);
    std::os::unix::fs::symlink(&target, &localtime)?;
    Ok(())
}

fn write_nftables(
    root: &Path,
    exposes: &[(u16, ExposeProtocol)],
) -> Result<(), RuntimeConfigError> {
    let nft_dir = root.join("etc").join("nftables.d");
    fs::create_dir_all(&nft_dir)?;
    let mut body = String::new();
    body.push_str("# Generated by UMF builder — UMF EXPOSE directives.\n");
    body.push_str("# Default-deny inbound; only explicitly-exposed ports are reachable.\n");
    body.push_str("table inet umf {\n");
    body.push_str("    chain input {\n");
    body.push_str("        type filter hook input priority filter; policy drop;\n");
    // Always allow loopback + already-established connections.
    body.push_str("        iif lo accept\n");
    body.push_str("        ct state established,related accept\n");
    body.push_str("        ip protocol icmp accept\n");
    body.push_str("        ip6 nexthdr ipv6-icmp accept\n");
    for (port, proto) in exposes {
        let proto_str = match proto {
            ExposeProtocol::Tcp => "tcp",
            ExposeProtocol::Udp => "udp",
        };
        body.push_str(&format!("        {proto_str} dport {port} accept\n",));
    }
    body.push_str("    }\n");
    body.push_str("}\n");

    let mut f = fs::File::create(nft_dir.join("umf-expose.nft"))?;
    f.write_all(body.as_bytes())?;
    Ok(())
}

/// Enable a service in the init system. Returns `true` when something
/// was written, `false` when the init system doesn't have an enable
/// concept (`Binary`).
fn enable_service(
    root: &Path,
    init_system: Option<InitSystemKind>,
    service: &ServiceUnitName,
) -> Result<bool, RuntimeConfigError> {
    match init_system {
        Some(InitSystemKind::Systemd) => {
            let unit = service.with_default_suffix(UnitSuffix::Service);
            let wants_dir = root
                .join("etc")
                .join("systemd")
                .join("system")
                .join("multi-user.target.wants");
            fs::create_dir_all(&wants_dir)?;
            let link = wants_dir.join(&unit);
            if link.exists() || link.is_symlink() {
                fs::remove_file(&link)?;
            }
            let target = PathBuf::from("/usr/lib/systemd/system").join(&unit);
            std::os::unix::fs::symlink(&target, &link)?;
            Ok(true)
        }
        Some(InitSystemKind::OpenRc) => {
            let service_name = service.bare_name();
            let runlevel_dir = root.join("etc").join("runlevels").join("default");
            fs::create_dir_all(&runlevel_dir)?;
            let link = runlevel_dir.join(service_name);
            if link.exists() || link.is_symlink() {
                fs::remove_file(&link)?;
            }
            let target = PathBuf::from("/etc/init.d").join(service_name);
            std::os::unix::fs::symlink(&target, &link)?;
            Ok(true)
        }
        Some(InitSystemKind::Binary) | None => Ok(false),
    }
}

/// Disable a service. For systemd this is a "mask" — symlink to /dev/null
/// — which is the standard way to disable a service that's pre-enabled
/// in the underlying ROOTFS. For OpenRC we remove the runlevel symlink
/// if it exists; if it doesn't, no-op.
fn disable_service(
    root: &Path,
    init_system: Option<InitSystemKind>,
    service: &ServiceUnitName,
) -> Result<bool, RuntimeConfigError> {
    match init_system {
        Some(InitSystemKind::Systemd) => {
            let unit = service.with_default_suffix(UnitSuffix::Service);
            // Mask: symlink the unit to /dev/null in /etc/systemd/system.
            let system_dir = root.join("etc").join("systemd").join("system");
            fs::create_dir_all(&system_dir)?;
            let link = system_dir.join(&unit);
            if link.exists() || link.is_symlink() {
                fs::remove_file(&link)?;
            }
            std::os::unix::fs::symlink(PathBuf::from("/dev/null"), &link)?;
            Ok(true)
        }
        Some(InitSystemKind::OpenRc) => {
            let service_name = service.bare_name();
            let link = root
                .join("etc")
                .join("runlevels")
                .join("default")
                .join(service_name);
            if link.exists() || link.is_symlink() {
                fs::remove_file(&link)?;
            }
            // Even if it didn't exist, we count this as a disable action —
            // the intent was expressed.
            Ok(true)
        }
        Some(InitSystemKind::Binary) | None => Ok(false),
    }
}

// ── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;
    use umf_parser::parse;

    fn first_stage_from(src: &str) -> umf_core::ast::Stage {
        let ast = parse(src).expect("parse");
        ast.stages.into_iter().next().expect("stage")
    }

    #[test]
    fn hostname_writes_etc_hostname() {
        let stage =
            first_stage_from("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nHOSTNAME alpine-vm\n");
        let mut staging = BuildStaging::new().expect("staging");
        let report = apply_runtime_config(&stage, &mut staging).expect("apply");
        assert_eq!(report.hostname.as_deref(), Some("alpine-vm"));
        let path = staging.path().join("etc").join("hostname");
        assert_eq!(fs::read_to_string(&path).unwrap(), "alpine-vm\n");
    }

    #[test]
    fn locale_writes_etc_locale_conf() {
        let stage =
            first_stage_from("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nLOCALE en_US.UTF-8\n");
        let mut staging = BuildStaging::new().expect("staging");
        let report = apply_runtime_config(&stage, &mut staging).expect("apply");
        assert_eq!(report.locale.as_deref(), Some("en_US.UTF-8"));
        let conf = fs::read_to_string(staging.path().join("etc").join("locale.conf")).unwrap();
        assert!(conf.contains("LANG=en_US.UTF-8"));
    }

    #[test]
    fn timezone_creates_localtime_symlink() {
        let stage = first_stage_from(
            "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nTIMEZONE Europe/Paris\n",
        );
        let mut staging = BuildStaging::new().expect("staging");
        let report = apply_runtime_config(&stage, &mut staging).expect("apply");
        assert_eq!(report.timezone.as_deref(), Some("Europe/Paris"));
        let path = staging.path().join("etc").join("localtime");
        let target = fs::read_link(&path).unwrap();
        assert_eq!(target, PathBuf::from("/usr/share/zoneinfo/Europe/Paris"));
    }

    #[test]
    fn expose_writes_nftables_with_default_deny() {
        let stage = first_stage_from(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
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
    }

    #[test]
    fn enable_creates_systemd_wants_symlink_by_default() {
        let stage = first_stage_from(
            "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nENABLE sshd.service\n",
        );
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
             FIRMWARE uefi\n\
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
        let stage = first_stage_from(
            "FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nDISABLE getty@tty1.service\n",
        );
        let mut staging = BuildStaging::new().expect("staging");
        let report = apply_runtime_config(&stage, &mut staging).expect("apply");
        assert_eq!(report.disabled_services, 1);
        let link = staging.path().join("etc/systemd/system/getty@tty1.service");
        assert_eq!(fs::read_link(&link).unwrap(), PathBuf::from("/dev/null"));
    }

    #[test]
    fn entrypoint_none_errors() {
        let stage =
            first_stage_from("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nENTRYPOINT none\n");
        let mut staging = BuildStaging::new().expect("staging");
        let err = apply_runtime_config(&stage, &mut staging).unwrap_err();
        assert!(matches!(err, RuntimeConfigError::EntrypointNone));
    }

    #[test]
    fn entrypoint_binary_makes_enable_a_no_op() {
        let stage = first_stage_from(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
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
        let stage =
            first_stage_from("FROM imagilux/kernel-linux:7.0\nFIRMWARE uefi\nEXPOSE 80/tcp\n");
        let mut staging = BuildStaging::new().expect("staging");
        apply_runtime_config(&stage, &mut staging).expect("apply");
        let link = staging
            .path()
            .join("etc/systemd/system/multi-user.target.wants/nftables.service");
        assert!(link.is_symlink(), "nftables service not enabled");
    }
}
