//! `umf doctor` — report which host runtimes UMF needs versus what's
//! installed, with an optional per-source build verdict.

use std::path::Path;
use std::process::ExitCode;

use umf_builder::host_requirements::{
    DetectedRuntimes, ForwardPolicy, KvmStatus, NetworkEgress, SysctlState, compute_requirements,
    detect_all, detect_network_egress, verify_requirements,
};
use umf_core::architecture::Architecture;
use umf_core::ast::{Ast, FromSource};
use umf_oci::registry::ImageLayout;

/// Print the host runtime report and, when `path` is given, a scoped
/// "this build needs …" verdict.
pub(crate) fn run_doctor(path: Option<&Path>) -> ExitCode {
    let detected = detect_all();
    print_doctor_report(&detected);
    println!();
    print_network_egress_report(&detect_network_egress());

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
                    let _ = umf_parser::diagnostics::report_all(
                        &diagnostics,
                        &mut stderr,
                        &source_name,
                        &source,
                    );
                    return ExitCode::FAILURE;
                }
                Ok(ast) => {
                    let required = compute_requirements(&ast, probe_bootable_cached(&ast));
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

/// Best-effort, cache-only bootable check for the doctor verdict: a `FROM`
/// resolving to a cached `type=kernel` artifact. doctor does no network I/O, so
/// an un-pulled kernel reads as "not bootable" here — the verdict is advisory,
/// and `umf build` resolves the target authoritatively.
fn probe_bootable_cached(ast: &Ast) -> bool {
    let Some(stage) = ast.stages.first() else {
        return false;
    };
    let FromSource::Reference(r) = &stage.from.source else {
        return false;
    };
    let Ok(layout_dir) = crate::cli::util::default_layout_dir() else {
        return false;
    };
    let Ok(layout) = ImageLayout::init(&layout_dir) else {
        return false;
    };
    umf_builder::introspect::introspect(&layout, r.value.as_str())
        .map(|p| p.kind.is_kernel())
        .unwrap_or(false)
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
    println!("  seccomp: {}", seccomp_report());
}

/// Best-effort verdict on the seccomp syscall filter applied to RUN steps.
///
/// The default profile is compiled into the binary and applied by
/// libcontainer (built with its `libseccomp` feature), so a healthy build
/// always carries it. We still parse the embedded profile here so a
/// corrupted resource shows up as a clear doctor finding rather than a
/// surprise at the first RUN. The runtime side links `libseccomp.so`; if it
/// were missing the binary would not have started, so this line is advisory.
fn seccomp_report() -> String {
    match umf_engine::seccomp::default_profile() {
        Ok(profile) => {
            let allowed: usize = profile
                .syscalls()
                .as_ref()
                .map(|blocks| blocks.iter().map(|b| b.names().len()).sum())
                .unwrap_or(0);
            format!(
                "default profile active (deny-by-default, {allowed} syscalls allowed) on RUN steps"
            )
        }
        Err(err) => format!("UNAVAILABLE — vendored default profile failed to load: {err}"),
    }
}

/// Report host readiness for NAT'd egress on container `RUN` steps. None of
/// these block a build whose `RUN` steps don't reach the network; they explain
/// why one that does (``apt``/``git``/``curl``) might fail.
fn print_network_egress_report(net: &NetworkEgress) {
    println!("Container RUN-step network egress (NAT out through the host):");

    match &net.nft_path {
        Some(p) => println!("  nft: {}", p.display()),
        None => println!(
            "  nft: <none on PATH> — install `nftables`; the masquerade rule can't be programmed without it"
        ),
    }

    match net.ip_forward {
        SysctlState::Enabled => println!("  net.ipv4.ip_forward: enabled"),
        SysctlState::Disabled => println!(
            "  net.ipv4.ip_forward: disabled — UMF enables it per build, but a host that forces it off (sysctl) will block egress"
        ),
        SysctlState::Unknown => {
            println!("  net.ipv4.ip_forward: unknown (couldn't read /proc/sys)")
        }
    }

    match net.forward_policy {
        ForwardPolicy::Accept => println!("  FORWARD policy: accept"),
        ForwardPolicy::Drop => println!(
            "  FORWARD policy: DROP — a default-drop forward chain silently blocks NAT'd egress; \
             allow the container subnet (default 10.69.0.0/16) or the `umfv*` veths"
        ),
        ForwardPolicy::Unknown => println!(
            "  FORWARD policy: unknown — re-run as root (`sudo umf doctor`) to inspect the nftables ruleset"
        ),
    }
}
