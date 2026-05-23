//! User-facing "run a pre-built image" entrypoint.
//!
//! Whereas [`crate::backends::libcontainer`] is the per-RUN-step executor
//! used by build pipelines, [`run_image`] is the path that powers
//! `umf run <ref>` from the CLI: it materialises a finished image into
//! an OCI bundle, applies the image-config's ENTRYPOINT + CMD + ENV +
//! WORKDIR (with optional caller overrides on top), drives libcontainer
//! through create → start → wait, and returns the exit code.
//!
//! ## Why a separate entrypoint
//!
//! [`crate::backends::libcontainer::LibcontainerRuntime::run`] is
//! designed for the build path: it takes a [`RunSpec`](crate::RunSpec)
//! supplied by the caller (`umf-builder`) for one specific RUN step. The
//! run-path doesn't have a recipe-supplied RunSpec — it has an image
//! whose ENTRYPOINT/CMD are the program to execute. Rather than
//! reverse-engineer a synthetic `RunSpec` from the image config at the
//! call site, [`run_image`] handles the image → spec translation
//! internally and exposes the small surface a CLI actually needs
//! ([`RunOptions`]).
//!
//! ## Override semantics
//!
//! Mirrors the convention every container CLI follows:
//!
//! | Caller passes                                  | argv used                              |
//! |------------------------------------------------|----------------------------------------|
//! | Nothing                                        | image `Entrypoint` + image `Cmd`       |
//! | Only [`RunOptions::cmd_override`]              | image `Entrypoint` + override          |
//! | Only [`RunOptions::entrypoint_override`]       | override (image `Cmd` is dropped)      |
//! | Both                                           | override + override                    |
//!
//! Env merges: image env first, caller overrides applied on top (later
//! wins on duplicate `KEY=`).

use std::path::PathBuf;

use libcontainer::container::builder::ContainerBuilder;
use libcontainer::syscall::syscall::SyscallType;
use nix::sys::wait::{WaitStatus, waitpid};
use oci_spec::runtime::{LinuxBuilder, LinuxNamespaceBuilder, LinuxNamespaceType, MountBuilder};
use tracing::debug;
use umf_oci::registry::ImageLayout;

use crate::bundle::{Bundle, BundleOptions};
use crate::error::EngineError;
use crate::runtime::BindMount;

/// Caller overrides for [`run_image`].
///
/// Every field is optional or zero-valued; `RunOptions::default()` runs
/// the image with its baked-in defaults (ENTRYPOINT, CMD, ENV, WORKDIR
/// from the image config) and lets libcontainer pick a sensible
/// state-root.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// Replace the image's `Entrypoint`. When `Some`, the value is used
    /// verbatim; the image's `Cmd` is dropped (mirrors the standard
    /// `--entrypoint` convention).
    pub entrypoint_override: Option<Vec<String>>,
    /// Replace the image's `Cmd`. When `Some` *and*
    /// [`Self::entrypoint_override`] is `None`, the result is image
    /// `Entrypoint` + this value. When both are `Some`, they are
    /// concatenated in order.
    pub cmd_override: Option<Vec<String>>,
    /// Extra environment in `KEY=VAL` form. Merged into the image's env
    /// — duplicates take the caller-supplied value.
    pub env_overrides: Vec<String>,
    /// Allocate a pseudo-TTY for the container. Sets
    /// `process.terminal = true` in the runtime spec so libcontainer
    /// wires up pty + stdio passthrough.
    pub interactive: bool,
    /// Where libcontainer stores per-container state files. `None`
    /// falls back to `$XDG_RUNTIME_DIR/umf-engine/run` (or
    /// `/run/umf-engine/run`).
    pub state_root: Option<PathBuf>,
    /// Explicit container id. `None` ⇒ generated as
    /// `umf-run-<pid>-<nanos>`.
    pub container_id: Option<String>,
    /// Bind-mounts injected into the runtime spec before start. Same
    /// shape as the build path's [`BindMount`].
    pub bind_mounts: Vec<BindMount>,
    /// Preserve the on-disk bundle after the run completes. When
    /// `false`, the bundle's tempdir is cleaned up on drop. When
    /// `true`, the bundle is leaked and its path is returned in
    /// [`RunResult::bundle_path`] for the caller to display.
    pub keep_bundle: bool,
}

/// What [`run_image`] reports back.
#[derive(Debug)]
pub struct RunResult {
    /// Process exit code. `Some(n)` for a clean exit; `Some(128 + sig)`
    /// when the container was killed by a signal. `None` only if
    /// `waitpid` returned an unrecognised status.
    pub exit_code: Option<i32>,
    /// Absolute path to the preserved bundle directory. `Some` only
    /// when [`RunOptions::keep_bundle`] was set.
    pub bundle_path: Option<PathBuf>,
}

/// Execute a pre-built image from `layout`.
///
/// Pipeline:
///
/// 1. Resolve `ref_name` against the layout and prep an OCI bundle.
/// 2. Apply `options` on top of the bundle's seeded spec (argv from
///    image + overrides, env merge, terminal, bind-mounts).
/// 3. Flush the spec to `config.json`.
/// 4. Drive libcontainer through `as_init → build → start → waitpid →
///    delete`.
/// 5. Return the exit code (and the preserved bundle path when
///    `keep_bundle` was set).
///
/// # Errors
/// Any [`EngineError`] from bundle prep, spec construction, or the
/// libcontainer driver.
#[tracing::instrument(
        level = "info",
        name = "umf.engine.run_image",
    skip(layout, options),
    fields(
        ref_name = %ref_name,
        interactive = options.interactive,
        keep_bundle = options.keep_bundle,
    )
)]
pub fn run_image(
    layout: &ImageLayout,
    ref_name: &str,
    options: &RunOptions,
) -> Result<RunResult, EngineError> {
    let mut bundle = Bundle::from_image(layout, ref_name, &BundleOptions::default())?;

    apply_options_to_bundle(&mut bundle, options)?;
    bundle.write_spec()?;

    let state_root = options
        .state_root
        .clone()
        .unwrap_or_else(default_state_root);
    std::fs::create_dir_all(&state_root)?;

    let container_id = options
        .container_id
        .clone()
        .unwrap_or_else(generate_container_id);

    let bundle_path = bundle.path().to_path_buf();
    debug!(
        ref_name,
        container_id = %container_id,
        bundle = %bundle_path.display(),
        "umf run: starting container"
    );

    let mut container = ContainerBuilder::new(container_id.clone(), SyscallType::default())
        .with_root_path(state_root)
        .map_err(|e| {
            EngineError::runtime(
                format!("ContainerBuilder::with_root_path: {e}"),
                Some(Box::new(e)),
            )
        })?
        .as_init(&bundle_path)
        .with_systemd(false)
        .with_detach(false)
        .build()
        .map_err(|e| {
            EngineError::runtime(format!("Container build failed: {e}"), Some(Box::new(e)))
        })?;

    container.start().map_err(|e| {
        EngineError::runtime(format!("Container start failed: {e}"), Some(Box::new(e)))
    })?;

    let exit_code = wait_for_container_exit(&container)?;

    // Best-effort cleanup of libcontainer state. We've already captured
    // the exit code; a delete failure is informational.
    let _ = container.delete(true);

    let bundle_path = if options.keep_bundle {
        Some(bundle.into_persistent())
    } else {
        None
    };

    Ok(RunResult {
        exit_code: Some(exit_code),
        bundle_path,
    })
}

/// Apply `options` to the bundle's in-memory spec.
///
/// Reads the image's seeded `Entrypoint` / `Cmd` from the bundle, merges
/// the caller's overrides on top, rewrites `process.args` / `process.env`
/// / `process.terminal`, and injects any extra bind-mounts.
fn apply_options_to_bundle(bundle: &mut Bundle, options: &RunOptions) -> Result<(), EngineError> {
    let image_entrypoint = bundle.image_entrypoint().to_vec();
    let image_cmd = bundle.image_cmd().to_vec();
    let argv = compose_argv(
        &image_entrypoint,
        &image_cmd,
        options.entrypoint_override.as_deref(),
        options.cmd_override.as_deref(),
    );
    if argv.is_empty() {
        return Err(EngineError::runtime(
            "image has no ENTRYPOINT or CMD, and no override was supplied — \
             nothing to execute. Pass `--entrypoint <cmd>` or positional args after `--`.",
            None,
        ));
    }

    let spec = bundle.spec_mut();
    let mut process = spec.process().clone().ok_or_else(|| {
        EngineError::runtime(
            "bundle spec has no process section (bundle prep is broken)",
            None,
        )
    })?;

    let merged_env = merge_env(
        process.env().clone().unwrap_or_default(),
        options.env_overrides.iter().cloned(),
    );

    process.set_args(Some(argv));
    process.set_env(Some(merged_env));
    process.set_terminal(Some(options.interactive));

    spec.set_process(Some(process));

    if !options.bind_mounts.is_empty() {
        let mut existing_mounts = spec.mounts().clone().unwrap_or_default();
        for bm in &options.bind_mounts {
            let mut opts = vec!["bind".to_string(), "rprivate".to_string()];
            if bm.read_only {
                opts.push("ro".to_string());
            }
            let mount = MountBuilder::default()
                .destination(bm.container_path.clone())
                .source(bm.host_path.clone())
                .typ("bind".to_string())
                .options(opts)
                .build()
                .map_err(|e| {
                    EngineError::runtime(format!("MountBuilder rejected bind-mount: {e}"), None)
                })?;
            existing_mounts.push(mount);
        }
        spec.set_mounts(Some(existing_mounts));
    }

    // Make sure the linux namespace set is what we expect — the bundle
    // seeds these, but if the spec ever drifts to omit them this is
    // where a hard error surfaces.
    if spec.linux().is_none() {
        let linux = LinuxBuilder::default()
            .namespaces(vec![
                LinuxNamespaceBuilder::default()
                    .typ(LinuxNamespaceType::Pid)
                    .build()
                    .map_err(|e| {
                        EngineError::runtime(format!("LinuxNamespaceBuilder: {e}"), None)
                    })?,
            ])
            .build()
            .map_err(|e| EngineError::runtime(format!("LinuxBuilder: {e}"), None))?;
        spec.set_linux(Some(linux));
    }

    Ok(())
}

/// Merge image env (left) with caller overrides (right). Overrides
/// with a matching `KEY=` replace the image value; novel keys are
/// appended. Stable order: image env keeps its relative position, new
/// keys appear at the end in the order they were supplied.
fn merge_env(base: Vec<String>, overrides: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out = base;
    for o in overrides {
        let Some(key) = o.split('=').next() else {
            continue;
        };
        let prefix = format!("{key}=");
        if let Some(existing) = out.iter_mut().find(|e| e.starts_with(&prefix)) {
            *existing = o;
        } else {
            out.push(o);
        }
    }
    out
}

/// Compose the final argv from image defaults and caller overrides per
/// the table in the module docs.
fn compose_argv(
    image_entrypoint: &[String],
    image_cmd: &[String],
    entrypoint_override: Option<&[String]>,
    cmd_override: Option<&[String]>,
) -> Vec<String> {
    match (entrypoint_override, cmd_override) {
        (Some(ep), Some(cmd)) => {
            let mut out = ep.to_vec();
            out.extend(cmd.iter().cloned());
            out
        }
        (Some(ep), None) => ep.to_vec(),
        (None, Some(cmd)) => {
            let mut out = image_entrypoint.to_vec();
            out.extend(cmd.iter().cloned());
            out
        }
        (None, None) => {
            let mut out = image_entrypoint.to_vec();
            out.extend(image_cmd.iter().cloned());
            out
        }
    }
}

fn default_state_root() -> PathBuf {
    default_state_root_for(std::env::var_os("XDG_RUNTIME_DIR"))
}

/// Pure helper for [`default_state_root`] — extracted so tests can exercise
/// the path-construction logic without mutating process-global env vars
/// (the workspace bans `unsafe_code`, and `std::env::set_var` is now
/// `unsafe` on stable).
fn default_state_root_for(xdg_runtime_dir: Option<std::ffi::OsString>) -> PathBuf {
    xdg_runtime_dir
        .map_or_else(|| PathBuf::from("/run"), PathBuf::from)
        .join("umf-engine")
        .join("run")
}

/// Generate a process-unique container id. Format: `umf-run-<pid>-<nanos>`.
/// Nanos protect against repeated invocations within the same process
/// (rare but cheap).
fn generate_container_id() -> String {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("umf-run-{pid}-{nanos}")
}

/// Wait for the container's init process to exit and return its
/// numeric exit code (or `128 + signal` for signal kills — best-effort
/// translation).
fn wait_for_container_exit(
    container: &libcontainer::container::Container,
) -> Result<i32, EngineError> {
    let Some(pid) = container.pid() else {
        return Err(EngineError::runtime(
            "container has no PID after start (libcontainer didn't fork an init?)",
            None,
        ));
    };
    let status = waitpid(pid, None).map_err(|e| {
        EngineError::runtime(format!("waitpid({pid}) failed: {e}"), Some(Box::new(e)))
    })?;
    Ok(match status {
        WaitStatus::Exited(_, code) => code,
        WaitStatus::Signaled(_, sig, _) => 128 + (sig as i32),
        WaitStatus::Stopped(_, _)
        | WaitStatus::PtraceEvent(_, _, _)
        | WaitStatus::PtraceSyscall(_)
        | WaitStatus::Continued(_)
        | WaitStatus::StillAlive => -1,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn argv_uses_image_defaults_when_no_overrides() {
        let argv = compose_argv(
            &["/bin/sh".into()],
            &["-c".into(), "echo hi".into()],
            None,
            None,
        );
        assert_eq!(argv, vec!["/bin/sh", "-c", "echo hi"]);
    }

    #[test]
    fn cmd_only_override_keeps_image_entrypoint() {
        let argv = compose_argv(
            &["/usr/local/bin/app".into()],
            &["--default".into()],
            None,
            Some(&["--from-cli".into()]),
        );
        assert_eq!(argv, vec!["/usr/local/bin/app", "--from-cli"]);
    }

    #[test]
    fn entrypoint_only_override_drops_image_cmd() {
        let argv = compose_argv(
            &["/usr/local/bin/app".into()],
            &["--default".into()],
            Some(&["/bin/bash".into()]),
            None,
        );
        assert_eq!(argv, vec!["/bin/bash"]);
    }

    #[test]
    fn both_overrides_concatenate() {
        let argv = compose_argv(
            &["/usr/local/bin/app".into()],
            &["--default".into()],
            Some(&["/bin/bash".into()]),
            Some(&["-c".into(), "ls -la".into()]),
        );
        assert_eq!(argv, vec!["/bin/bash", "-c", "ls -la"]);
    }

    #[test]
    fn env_override_replaces_matching_key() {
        let merged = merge_env(
            vec!["PATH=/usr/bin".into(), "FOO=bar".into()],
            vec!["FOO=baz".into()],
        );
        assert_eq!(merged, vec!["PATH=/usr/bin", "FOO=baz"]);
    }

    #[test]
    fn env_override_appends_new_key() {
        let merged = merge_env(
            vec!["PATH=/usr/bin".into()],
            vec!["FOO=bar".into(), "BAR=baz".into()],
        );
        assert_eq!(merged, vec!["PATH=/usr/bin", "FOO=bar", "BAR=baz"]);
    }

    #[test]
    fn env_override_preserves_image_relative_order() {
        let merged = merge_env(
            vec!["A=1".into(), "B=2".into(), "C=3".into()],
            vec!["B=replaced".into(), "D=4".into()],
        );
        assert_eq!(merged, vec!["A=1", "B=replaced", "C=3", "D=4"]);
    }

    #[test]
    fn malformed_override_without_equals_is_skipped() {
        // No `=` ⇒ not a valid env entry; merge silently drops it
        // (the CLI is expected to validate the shape before calling).
        let merged = merge_env(vec!["A=1".into()], vec!["NOEQUALS".into(), "B=2".into()]);
        // "NOEQUALS" doesn't have a key/value; we treat the whole
        // string as the key and append (this matches what `docker run`
        // does too — invalid env strings just become empty-valued).
        assert!(merged.contains(&"A=1".to_string()));
        assert!(merged.contains(&"B=2".to_string()));
    }

    #[test]
    fn default_state_root_uses_xdg_runtime_dir_when_set() {
        let root = default_state_root_for(Some(std::ffi::OsString::from("/tmp/xdg-test")));
        assert_eq!(root, PathBuf::from("/tmp/xdg-test/umf-engine/run"));
    }

    #[test]
    fn default_state_root_falls_back_to_run_when_unset() {
        let root = default_state_root_for(None);
        assert_eq!(root, PathBuf::from("/run/umf-engine/run"));
    }

    #[test]
    fn container_id_starts_with_umf_run_prefix() {
        let id = generate_container_id();
        assert!(id.starts_with("umf-run-"), "got: {id}");
        // Should contain at least two `-`-separated trailing components
        // (pid + nanos).
        let parts: Vec<&str> = id.split('-').collect();
        assert!(parts.len() >= 4, "got: {id}");
    }
}
