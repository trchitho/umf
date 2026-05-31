//! Unit tests for the `units` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::engine_build::directives::{apply_disable, apply_enable};
use crate::engine_build::state::test_support::{empty_state, upper_root_of_last};
use umf_core::ast::{Disable, Enable};

#[test]
fn enable_without_init_errors_at_materialisation() {
    let mut state = empty_state();
    let unit =
        umf_core::types::ServiceUnitName::new("nginx.service".to_string()).expect("valid service");
    let e = Enable {
        service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
        span: umf_core::ast::Span::new(0, 0),
    };
    apply_enable(&mut state, &e);
    // No ENTRYPOINT yet → no init_system → materialisation errors.
    let err = materialise_pending_units(&mut state).unwrap_err();
    match err {
        EngineBuildError::EnableWithoutInit { directive, unit } => {
            assert_eq!(directive, "ENABLE");
            assert_eq!(unit, "nginx.service");
        }
        other => panic!("expected EnableWithoutInit, got {other:?}"),
    }
}

#[test]
fn enable_with_systemd_emits_wants_symlink() {
    let mut state = empty_state();
    state.init_system = Some(InitSystem::Systemd);
    let unit =
        umf_core::types::ServiceUnitName::new("nginx.service".to_string()).expect("valid service");
    apply_enable(
        &mut state,
        &Enable {
            service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    materialise_pending_units(&mut state).expect("materialise");
    let upper = upper_root_of_last(&state);
    let wants = upper.join("etc/systemd/system/multi-user.target.wants/nginx.service");
    let meta = std::fs::symlink_metadata(&wants).expect("lstat wants");
    assert!(meta.file_type().is_symlink());
    let target = std::fs::read_link(&wants).expect("readlink wants");
    assert_eq!(
        target.to_string_lossy(),
        "/usr/lib/systemd/system/nginx.service"
    );
}

#[test]
fn disable_with_systemd_emits_dev_null_mask() {
    let mut state = empty_state();
    state.init_system = Some(InitSystem::Systemd);
    let unit =
        umf_core::types::ServiceUnitName::new("bad.service".to_string()).expect("valid service");
    apply_disable(
        &mut state,
        &Disable {
            service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    materialise_pending_units(&mut state).expect("materialise");
    let upper = upper_root_of_last(&state);
    let masked = upper.join("etc/systemd/system/bad.service");
    let target = std::fs::read_link(&masked).expect("readlink mask");
    assert_eq!(target.to_string_lossy(), "/dev/null");
}

#[test]
fn enable_with_openrc_emits_runlevel_symlink() {
    let mut state = empty_state();
    state.init_system = Some(InitSystem::OpenRc);
    let unit = umf_core::types::ServiceUnitName::new("crond".to_string()).expect("valid service");
    apply_enable(
        &mut state,
        &Enable {
            service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    materialise_pending_units(&mut state).expect("materialise");
    let upper = upper_root_of_last(&state);
    let target =
        std::fs::read_link(upper.join("etc/runlevels/default/crond")).expect("readlink crond");
    assert_eq!(target.to_string_lossy(), "/etc/init.d/crond");
}

#[test]
fn disable_with_openrc_writes_whiteout() {
    let mut state = empty_state();
    state.init_system = Some(InitSystem::OpenRc);
    let unit =
        umf_core::types::ServiceUnitName::new("unwanted".to_string()).expect("valid service");
    apply_disable(
        &mut state,
        &Disable {
            service: umf_core::ast::Spanned::new(unit, umf_core::ast::Span::new(0, 0)),
            span: umf_core::ast::Span::new(0, 0),
        },
    );
    materialise_pending_units(&mut state).expect("materialise");
    let upper = upper_root_of_last(&state);
    let whiteout = upper.join("etc/runlevels/default/.wh.unwanted");
    assert!(whiteout.exists(), "whiteout marker missing");
}
