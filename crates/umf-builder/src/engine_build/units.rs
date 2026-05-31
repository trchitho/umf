//! Init-system unit materialisation.
//!
//! Queued `ENABLE`/`DISABLE` actions are turned into a single synthesised
//! layer at end-of-stage, once the stage's init system is known. Also
//! hosts [`stage_upper_via`], the staging-dir boilerplate shared by the
//! synthesised-layer directives (HOSTNAME / LOCALE / TIMEZONE).

use std::path::Path;

use tempfile::TempDir;
use umf_engine::error::EngineError;
use umf_engine::overlay::PersistedUpper;

use super::EngineBuildError;
use super::state::{BuildState, InitSystem, UnitAction, UnitOp};

/// Materialise queued `ENABLE`/`DISABLE` actions into a final synthesised
/// layer. Called after all directives have been processed for the stage —
/// once we know the stage's init system.
pub(crate) fn materialise_pending_units(state: &mut BuildState) -> Result<(), EngineBuildError> {
    if state.pending_units.is_empty() {
        return Ok(());
    }

    let Some(init) = state.init_system else {
        // SAFETY: we returned early above when `pending_units` is empty,
        // so `first()` is `Some` here. Clippy doesn't track that
        // invariant; surface a synthesised error rather than `expect`.
        let action = state.pending_units.first().ok_or_else(|| {
            EngineError::runtime("BUG: pending_units empty after non-empty check", None)
        })?;
        return Err(EngineBuildError::EnableWithoutInit {
            directive: match action.op {
                UnitOp::Enable => "ENABLE",
                UnitOp::Disable => "DISABLE",
            },
            unit: action.unit.clone(),
        });
    };

    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;

    let actions = std::mem::take(&mut state.pending_units);
    let mut history_lines: Vec<String> = Vec::new();
    for action in &actions {
        match init {
            InitSystem::Systemd => materialise_systemd_unit(&upper_root, action)?,
            InitSystem::OpenRc => materialise_openrc_unit(&upper_root, action)?,
        }
        let verb = match action.op {
            UnitOp::Enable => "ENABLE",
            UnitOp::Disable => "DISABLE",
        };
        history_lines.push(format!("{verb} {}", action.unit));
    }
    let history_line = history_lines.join("; ");
    let persisted = PersistedUpper::from_owned_tempdir(upper_holder, upper_root);
    state.push_new_layer(persisted, history_line)?;
    Ok(())
}

/// systemd convention:
/// - ENABLE: `/etc/systemd/system/multi-user.target.wants/<unit>` → `/usr/lib/systemd/system/<unit>`.
/// - DISABLE: `/etc/systemd/system/<unit>` → `/dev/null` (masked).
fn materialise_systemd_unit(
    upper_root: &Path,
    action: &UnitAction,
) -> Result<(), EngineBuildError> {
    match action.op {
        UnitOp::Enable => crate::runtime_writer::write_enable_link(
            upper_root,
            crate::runtime_writer::InitSystem::Systemd,
            &action.unit,
        )?,
        UnitOp::Disable => crate::runtime_writer::write_systemd_mask(upper_root, &action.unit)?,
    }
    Ok(())
}

/// OpenRC convention:
/// - ENABLE: standard runlevel symlink via [`crate::runtime_writer`].
/// - DISABLE: OCI whiteout marker (`.wh.<unit>`) under
///   `/etc/runlevels/default/`. The container target writes a whiteout
///   so the runtime overlay reads it as a deletion of the lower-layer
///   entry. (The bootable target's `runtime_config.rs` removes physically
///   instead, since staging IS the rootfs being built.)
fn materialise_openrc_unit(upper_root: &Path, action: &UnitAction) -> Result<(), EngineBuildError> {
    match action.op {
        UnitOp::Enable => crate::runtime_writer::write_enable_link(
            upper_root,
            crate::runtime_writer::InitSystem::OpenRc,
            &action.unit,
        )?,
        UnitOp::Disable => crate::runtime_writer::write_oci_whiteout(
            upper_root,
            &format!("etc/runlevels/default/{}", action.unit),
        )?,
    }
    Ok(())
}

/// Helper: build a tempdir, invoke `apply` against its `upper/`
/// subdirectory, and wrap the result as a `PersistedUpper` for
/// packaging into a layer. Used by `apply_hostname` / `apply_locale` /
/// `apply_timezone` to share the staging boilerplate.
pub(crate) fn stage_upper_via<F>(apply: F) -> Result<PersistedUpper, EngineBuildError>
where
    F: FnOnce(&Path) -> std::io::Result<()>,
{
    let upper_holder = TempDir::new()?;
    let upper_root = upper_holder.path().join("upper");
    std::fs::create_dir_all(&upper_root)?;
    apply(&upper_root)?;
    Ok(PersistedUpper::from_owned_tempdir(upper_holder, upper_root))
}

#[cfg(test)]
mod tests;
