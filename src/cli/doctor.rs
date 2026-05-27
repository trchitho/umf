//! `umf doctor` — report which host runtimes UMF needs versus what's
//! installed, with an optional per-source build verdict.

use std::path::Path;
use std::process::ExitCode;

use umf_builder::host_requirements::{
    DetectedRuntimes, KvmStatus, compute_requirements, detect_all, verify_requirements,
};
use umf_core::architecture::Architecture;

/// Print the host runtime report and, when `path` is given, a scoped
/// "this build needs …" verdict.
pub(crate) fn run_doctor(path: Option<&Path>) -> ExitCode {
    let detected = detect_all();
    print_doctor_report(&detected);

    // When a source is supplied, scope a per-build verdict. The path may
    // be a recipe file or a directory holding a Containerfile/Dockerfile;
    // a bare `umf doctor` (no path) stays the host-only report above.
    if let Some(path) = path {
        println!();
        let recipe = match crate::cli::util::resolve_recipe(Some(path), None) {
            Ok(r) => r.recipe,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::FAILURE;
            }
        };
        match std::fs::read_to_string(&recipe) {
            Err(err) => {
                eprintln!("error: cannot read {}: {err}", recipe.display());
                return ExitCode::FAILURE;
            }
            Ok(source) => match umf_parser::parse(&source) {
                Err(diagnostics) => {
                    let source_name = recipe.display().to_string();
                    let mut stderr = std::io::stderr().lock();
                    for diag in &diagnostics {
                        let _ = umf_parser::diagnostics::report(
                            diag,
                            &mut stderr,
                            &source_name,
                            &source,
                        );
                    }
                    return ExitCode::FAILURE;
                }
                Ok(ast) => {
                    let required = compute_requirements(&ast);
                    println!("This build needs:");
                    if required.qemu {
                        println!(
                            "  - {} ({})",
                            Architecture::host().qemu_binary_name(),
                            if detected.qemu_path.is_some() {
                                "FOUND".to_string()
                            } else {
                                "MISSING".to_string()
                            },
                        );
                    }
                    if required.kvm {
                        println!(
                            "  - /dev/kvm ({})",
                            match detected.kvm_status {
                                KvmStatus::Accessible => "ACCESSIBLE".to_string(),
                                KvmStatus::PresentNoPermission =>
                                    "PRESENT BUT NO PERMISSION (add user to `kvm` group)".into(),
                                KvmStatus::Absent => "ABSENT (TCG fallback will be slow)".into(),
                            },
                        );
                    }
                    if !required.qemu && !required.kvm {
                        println!("  - nothing! (pure-Rust pipeline + umf-engine cover this build)");
                    }
                    match verify_requirements(&required) {
                        Ok(_) => println!("Status: ready to build."),
                        Err(err) => {
                            println!("Status: blocked");
                            eprintln!("{err}");
                            return ExitCode::FAILURE;
                        }
                    }
                }
            },
        }
    }

    ExitCode::SUCCESS
}

fn print_doctor_report(detected: &DetectedRuntimes) {
    println!("Detected runtimes on this host:");
    let qemu_name = Architecture::host().qemu_binary_name();
    match &detected.qemu_path {
        Some(p) => println!("  {qemu_name}: {}", p.display()),
        None => println!("  {qemu_name}: <none on PATH>"),
    }
    println!(
        "  /dev/kvm: {}",
        match detected.kvm_status {
            KvmStatus::Accessible => "accessible".to_string(),
            KvmStatus::PresentNoPermission =>
                "present, no permission (add user to `kvm` group)".into(),
            KvmStatus::Absent => "absent (no hardware acceleration)".into(),
        },
    );
    println!(
        "  container runtime: linked-in (umf-engine + libcontainer) \
         — always available; powers both `umf build` and `umf run` \
         without any external container CLI",
    );
}
