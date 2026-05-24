//! VM RUN-step orchestration.
//!
//! Walks a stage's directive list in source order, executing each `RUN` in a
//! micro-VM ([`run_step_vm`]) whose root is the build staging tree. `ENV`
//! directives encountered along the way accumulate into the environment that
//! subsequent RUN steps observe.

use umf_core::ast::{Directive, Stage};

use crate::kernel::KernelLayout;
use crate::vm_runner::{RunStepConfig, RunStepResult, run_step_vm};
use umf_oci::staging::BuildStaging;

use super::{DiskBuildError, DiskBuildOptions};

/// Walk the directive list in source order, picking out every `RUN`
/// directive and executing it in the micro-VM. ENV directives encountered
/// along the way accumulate into the environment subsequent RUN steps see.
pub(super) async fn run_all_run_directives(
    stage: &Stage,
    staging: &BuildStaging,
    kernel: &KernelLayout,
    options: &DiskBuildOptions,
) -> Result<Vec<RunStepResult>, DiskBuildError> {
    use std::collections::BTreeMap;
    use umf_core::ast::RunCommand;

    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut reports: Vec<RunStepResult> = Vec::new();

    for directive in &stage.directives {
        match directive {
            Directive::Env(e) => {
                env.insert(e.key.value.to_string(), e.value.value.to_string());
            }
            Directive::Run(r) => {
                let qemu_path = options
                    .qemu_path
                    .clone()
                    .ok_or(DiskBuildError::RunWithoutQemu)?;
                let command = match &r.command {
                    RunCommand::Shell(s) => s.value.clone(),
                    RunCommand::Exec(argv) => argv
                        .iter()
                        .map(|a| shell_quote(&a.value))
                        .collect::<Vec<_>>()
                        .join(" "),
                };
                let mut config =
                    RunStepConfig::new(qemu_path, options.kvm_available, command.clone());
                config.env = env.clone();

                let result = run_step_vm(staging, kernel, &config).await?;
                if result.exit_code != 0 {
                    return Err(DiskBuildError::RunStepFailed {
                        command: command.clone(),
                        exit_code: result.exit_code,
                        serial_output: result.serial_output.clone(),
                    });
                }
                reports.push(result);
            }
            _ => {}
        }
    }

    Ok(reports)
}

/// Conservative single-quote shell escape — wrap in single quotes,
/// escape embedded single quotes by closing-and-reopening with an
/// escaped literal. Used for `RUN` exec-form → shell translation.
fn shell_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str(r"'\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}
