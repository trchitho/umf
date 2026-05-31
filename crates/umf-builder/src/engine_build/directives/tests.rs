//! Unit tests for the `directives` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::engine_build::state::test_support::{empty_state, upper_root_of_last};
use tempfile::TempDir;

#[test]
fn truncate_for_prompt_is_char_safe() {
    // 78 ASCII + a multi-byte char at the truncation boundary: the old
    // `&oneline[..max-1]` byte-slice panicked here.
    let s = format!("{}é-and-some-more-text", "a".repeat(78));
    let out = truncate_for_prompt(&s, 80);
    assert!(out.ends_with('…'));
    assert!(out.chars().count() <= 80);
    // Short strings pass through unchanged.
    assert_eq!(truncate_for_prompt("RUN echo café", 80), "RUN echo café");
}

#[test]
fn add_destination_with_trailing_slash_appends_basename() {
    let src = std::path::PathBuf::from("/tmp/nginx.conf");
    assert_eq!(
        compute_add_destination("/etc/nginx/", &src),
        "/etc/nginx/nginx.conf"
    );
}

#[test]
fn add_destination_to_file_keeps_destination_verbatim() {
    let src = std::path::PathBuf::from("/tmp/source.txt");
    assert_eq!(
        compute_add_destination("/etc/target.txt", &src),
        "/etc/target.txt"
    );
}

#[test]
fn add_destination_for_directory_source_forces_directory_form() {
    let dir = TempDir::new().unwrap();
    // make src a directory
    let dst = compute_add_destination("/opt/foo", dir.path());
    assert_eq!(dst, "/opt/foo/");
}

#[test]
fn path_within_upper_strips_leading_slash() {
    let upper = std::path::Path::new("/tmp/staging/upper");
    assert_eq!(
        path_within_upper(upper, "/etc/foo"),
        std::path::PathBuf::from("/tmp/staging/upper/etc/foo"),
    );
    assert_eq!(
        path_within_upper(upper, "etc/foo"),
        std::path::PathBuf::from("/tmp/staging/upper/etc/foo"),
    );
}

#[test]
fn reject_traversal_blocks_parent_dir_in_source_and_destination() {
    // Sources that climb out of the containment root (#229).
    assert!(reject_traversal("source", "../../etc/passwd").is_err());
    assert!(reject_traversal("source", "a/../../b").is_err());
    // A cross-stage source like `ADD --from=s ../../../etc/shadow`.
    assert!(reject_traversal("source", "../../../etc/shadow").is_err());
    // Destinations that escape the upper-dir even after the leading-slash
    // strip in `path_within_upper`.
    assert!(reject_traversal("destination", "/../../etc/cron.d/x").is_err());
    assert!(reject_traversal("destination", "opt/../../escape").is_err());
}

#[test]
fn reject_traversal_allows_normal_paths() {
    assert!(reject_traversal("source", "foo/bar.conf").is_ok());
    assert!(reject_traversal("source", "./nginx.conf").is_ok());
    assert!(reject_traversal("destination", "/etc/app/app.conf").is_ok());
    assert!(reject_traversal("destination", "usr/local/bin/app").is_ok());
    // A bare `..`-free name with internal dots is fine.
    assert!(reject_traversal("source", "a.b.c/d..e").is_ok());
}

// ── UMF-native semantics — directives that emit synthesised
//     upper-dirs without invoking libcontainer ─────────────────────

#[test]
fn expose_appends_to_image_config_exposed_ports() {
    let mut state = empty_state();
    apply_expose(
        &mut state,
        &Expose {
            port: 80,
            protocol: ExposeProtocol::Tcp,
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    apply_expose(
        &mut state,
        &Expose {
            port: 443,
            protocol: ExposeProtocol::Tcp,
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    // Duplicate suppressed.
    apply_expose(
        &mut state,
        &Expose {
            port: 80,
            protocol: ExposeProtocol::Tcp,
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    assert_eq!(
        state.image_config.container.exposed_ports,
        vec!["80/tcp".to_string(), "443/tcp".to_string()],
    );
}

#[test]
fn hostname_synthesises_etc_hostname_layer() {
    let mut state = empty_state();
    let hostname_value =
        umf_core::types::HostnameValue::new("umf-host".to_string()).expect("valid hostname");
    let h = Hostname {
        hostname: umf_core::ast::Spanned::new(hostname_value, umf_core::ast::Span::new(0, 0)),
        span: umf_core::ast::Span::new(0, 0),
    };
    apply_hostname(&mut state, &h).expect("apply_hostname");
    let written = std::fs::read_to_string(upper_root_of_last(&state).join("etc/hostname"))
        .expect("read etc/hostname");
    assert_eq!(written, "umf-host\n");
}

#[test]
fn locale_writes_etc_locale_conf_with_lang_line() {
    let mut state = empty_state();
    let locale_value =
        umf_core::types::LocaleValue::new("en_US.UTF-8".to_string()).expect("valid locale");
    let l = Locale {
        locale: umf_core::ast::Spanned::new(locale_value, umf_core::ast::Span::new(0, 0)),
        span: umf_core::ast::Span::new(0, 0),
    };
    apply_locale(&mut state, &l).expect("apply_locale");
    let body = std::fs::read_to_string(upper_root_of_last(&state).join("etc/locale.conf"))
        .expect("read etc/locale.conf");
    assert_eq!(body, "LANG=en_US.UTF-8\n");
}

#[test]
fn timezone_writes_etc_timezone_and_localtime_symlink() {
    let mut state = empty_state();
    let zone = umf_core::types::IanaTimezone::new("Europe/Paris".to_string()).expect("valid zone");
    let t = Timezone {
        timezone: umf_core::ast::Spanned::new(zone, umf_core::ast::Span::new(0, 0)),
        span: umf_core::ast::Span::new(0, 0),
    };
    apply_timezone(&mut state, &t).expect("apply_timezone");
    let upper = upper_root_of_last(&state);
    // etc/timezone is plain text.
    let zone_text = std::fs::read_to_string(upper.join("etc/timezone")).expect("read tz");
    assert_eq!(zone_text, "Europe/Paris\n");
    // etc/localtime is a symlink to zoneinfo.
    let meta = std::fs::symlink_metadata(upper.join("etc/localtime")).expect("lstat tz");
    assert!(meta.file_type().is_symlink());
    let target = std::fs::read_link(upper.join("etc/localtime")).expect("readlink tz");
    assert_eq!(
        target.to_string_lossy(),
        "../usr/share/zoneinfo/Europe/Paris"
    );
}
