//! Pretty-print an [`Ast`] as a table-style summary for the CLI.
//!
//! Counterpart to `--format=json` and `--format=debug`: same AST, friendlier
//! rendering for terminal use. Lossy by design — long RUN commands are
//! truncated, span offsets are dropped. When AST round-tripping matters,
//! use JSON.

use std::path::Path;

use umf_core::ast::{
    Ast, BootloaderKind, Directive, EntrypointInit, ExposeProtocol, FirmwareKind, FromSource,
    RootfsSource, RunCommand, ShellKind, Stage,
};

/// Column width reserved for the directive name. Wider than the longest
/// keyword (`BOOTLOADER` = 10) by enough padding to keep `ENTRYPOINT` aligned
/// with the rest.
const DIRECTIVE_COL_WIDTH: usize = 11;

/// Maximum width (in characters) for the rendered directive *value*. Long
/// values are truncated with an ellipsis so the table stays readable on
/// 80-column terminals.
const MAX_VALUE_WIDTH: usize = 80;

/// Total width (in characters) of the stage heading rule.
const HEADING_WIDTH: usize = 64;

/// Render `ast` (parsed from `source_path`) as a table-style summary.
#[must_use]
pub fn render_ast(ast: &Ast, source_path: &Path) -> String {
    let mut out = String::new();
    out.push_str(&format!("File: {}\n", source_path.display()));
    let count = ast.stages.len();
    out.push_str(&format!(
        "{count} {}\n",
        if count == 1 { "stage" } else { "stages" }
    ));

    for (i, stage) in ast.stages.iter().enumerate() {
        out.push('\n');
        render_stage(stage, i + 1, &mut out);
    }
    out
}

fn render_stage(stage: &Stage, index: usize, out: &mut String) {
    // Header rule, e.g. `═══ Stage 1 ═════════════════════════════════`.
    let label = match &stage.name {
        Some(name) => format!("Stage {index} (AS {})", name.value),
        None => format!("Stage {index}"),
    };
    let lead = "═══ ";
    let trail_len = HEADING_WIDTH.saturating_sub(lead.chars().count() + label.chars().count() + 1);
    out.push_str(&format!("{lead}{label} {}\n", "═".repeat(trail_len.max(3))));

    // FROM is the structural first row.
    let from_value = match &stage.from.source {
        FromSource::Scratch => "scratch".to_string(),
        FromSource::Reference(r) => r.value.as_str().to_string(),
    };
    push_row(out, "FROM", &from_value);

    for directive in &stage.directives {
        render_directive(directive, out);
    }
}

fn render_directive(directive: &Directive, out: &mut String) {
    match directive {
        Directive::Label(d) => push_row(
            out,
            "LABEL",
            &format!("{} = {}", d.key.value, d.value.value),
        ),
        Directive::Env(d) => push_row(out, "ENV", &format!("{} = {}", d.key.value, d.value.value)),
        Directive::Arg(d) => {
            let value = match &d.default {
                Some(default) => format!("{} = {}", d.name.value, default.value),
                None => d.name.value.to_string(),
            };
            push_row(out, "ARG", &value);
        }
        Directive::Firmware(d) => {
            let v = match d.kind {
                FirmwareKind::None => "none",
                FirmwareKind::Uefi => "uefi",
                FirmwareKind::UefiSecure => "uefi-secure",
            };
            push_row(out, "FIRMWARE", v);
        }
        Directive::Bootloader(d) => {
            let v = match d.kind {
                BootloaderKind::Grub => "grub",
                BootloaderKind::SystemdBoot => "systemd-boot",
                BootloaderKind::None => "none",
            };
            push_row(out, "BOOTLOADER", v);
        }
        Directive::Rootfs(d) => {
            let v = match &d.source {
                RootfsSource::None => "none".to_string(),
                RootfsSource::Reference(r) => r.value.as_str().to_string(),
            };
            push_row(out, "ROOTFS", &v);
        }
        Directive::Shell(d) => {
            let v = match d.kind {
                ShellKind::Bash => "bash",
                ShellKind::Sh => "sh",
                ShellKind::Powershell => "powershell",
                ShellKind::None => "none",
            };
            push_row(out, "SHELL", v);
        }
        Directive::User(d) => push_row(out, "USER", d.name.value.as_str()),
        Directive::Workdir(d) => push_row(out, "WORKDIR", d.path.value.as_str()),
        Directive::Run(d) => {
            let cmd = match &d.command {
                RunCommand::Shell(s) => s.value.clone(),
                RunCommand::Exec(argv) => format_exec_form(argv),
            };
            push_row(out, "RUN", &cmd);
        }
        Directive::Add(d) => {
            let v = match &d.from {
                Some(from) => format!(
                    "{} → {}  (--from={})",
                    d.source.as_str(),
                    d.destination.value,
                    from.value
                ),
                None => format!("{} → {}", d.source.as_str(), d.destination.value),
            };
            push_row(out, "ADD", &v);
        }
        Directive::Entrypoint(d) => {
            let v = match &d.init {
                EntrypointInit::Systemd => "systemd".to_string(),
                EntrypointInit::OpenRc => "openrc".to_string(),
                EntrypointInit::None => "none".to_string(),
                EntrypointInit::Path(s) => s.value.clone(),
                EntrypointInit::Exec(argv) => format_exec_form(argv),
            };
            push_row(out, "ENTRYPOINT", &v);
        }
        Directive::Expose(d) => {
            let proto = match d.protocol {
                ExposeProtocol::Tcp => "tcp",
                ExposeProtocol::Udp => "udp",
            };
            push_row(out, "EXPOSE", &format!("{}/{}", d.port, proto));
        }
        Directive::Enable(d) => push_row(out, "ENABLE", d.service.value.as_str()),
        Directive::Disable(d) => push_row(out, "DISABLE", d.service.value.as_str()),
        Directive::Hostname(d) => push_row(out, "HOSTNAME", d.hostname.value.as_str()),
        Directive::Locale(d) => push_row(out, "LOCALE", d.locale.value.as_str()),
        Directive::Timezone(d) => push_row(out, "TIMEZONE", d.timezone.value.as_str()),
    }
}

fn format_exec_form(argv: &[umf_core::ast::Spanned<String>]) -> String {
    let parts: Vec<String> = argv
        .iter()
        .map(|a| format!("\"{}\"", a.value.replace('"', "\\\"")))
        .collect();
    format!("[{}]", parts.join(", "))
}

fn push_row(out: &mut String, name: &str, value: &str) {
    let value = truncate(value, MAX_VALUE_WIDTH);
    out.push_str(&format!("  {name:<DIRECTIVE_COL_WIDTH$} {value}\n"));
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut taken: String = s.chars().take(max.saturating_sub(1)).collect();
        taken.push('…');
        taken
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use umf_parser::parse;

    fn render(src: &str) -> String {
        let ast = parse(src).expect("parse");
        render_ast(&ast, &PathBuf::from("test.umf"))
    }

    #[test]
    fn minimal_scratch_renders_with_one_stage() {
        let out = render("FROM scratch\n");
        assert!(out.contains("File: test.umf"));
        assert!(out.contains("1 stage"));
        assert!(out.contains("Stage 1"));
        assert!(out.contains("FROM"));
        assert!(out.contains("scratch"));
    }

    #[test]
    fn vm_build_renders_firmware_and_entrypoint() {
        let out = render(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER systemd-boot\n\
             ROOTFS debian:bookworm\n\
             ENTRYPOINT systemd\n",
        );
        assert!(out.contains("imagilux/kernel-linux:7.0"));
        assert!(out.contains("FIRMWARE"));
        assert!(out.contains("uefi"));
        assert!(out.contains("BOOTLOADER"));
        assert!(out.contains("systemd-boot"));
        assert!(out.contains("ENTRYPOINT"));
        assert!(out.contains("systemd"));
    }

    #[test]
    fn entrypoint_path_renders_verbatim() {
        let out = render(
            "FROM imagilux/kernel-linux:7.0\n\
             FIRMWARE uefi\n\
             BOOTLOADER none\n\
             ROOTFS none\n\
             ENTRYPOINT /myapp --flag value\n",
        );
        assert!(out.contains("/myapp --flag value"));
    }

    #[test]
    fn entrypoint_exec_form_renders_as_argv_list() {
        let out =
            render("FROM alpine:3.21\nENTRYPOINT [\"/usr/sbin/nginx\", \"-g\", \"daemon off;\"]\n");
        assert!(out.contains("[\"/usr/sbin/nginx\", \"-g\", \"daemon off;\"]"));
    }

    #[test]
    fn add_with_from_shows_origin_stage() {
        let out = render(
            "FROM debian:bookworm AS builder\nRUN echo hi\n\nFROM alpine:3.21\nADD --from=builder /app /app\n",
        );
        assert!(out.contains("AS builder"));
        assert!(out.contains("/app → /app  (--from=builder)"));
    }

    #[test]
    fn multi_stage_renders_two_stage_headings() {
        let out = render(
            "FROM debian:bookworm AS builder\nRUN echo hi\n\nFROM alpine:3.21\nROOTFS alpine:3.21\n",
        );
        assert!(out.contains("Stage 1 (AS builder)"));
        assert!(out.contains("Stage 2"));
        assert!(out.contains("2 stages"));
    }

    #[test]
    fn long_run_command_truncated_with_ellipsis() {
        let long = "echo ".repeat(40); // far past MAX_VALUE_WIDTH
        let src = format!("FROM alpine:3.21\nRUN {long}\n");
        let out = render(&src);
        // Ellipsis appears, full repetition does not.
        assert!(out.contains('…'));
        assert!(!out.contains(&long.trim_end().to_string()));
    }

    #[test]
    fn label_renders_key_equals_value() {
        let out = render("FROM scratch\nLABEL author=Test\n");
        assert!(out.contains("LABEL"));
        assert!(out.contains("author = Test"));
    }

    #[test]
    fn expose_renders_port_slash_proto() {
        let out = render("FROM alpine:3.21\nEXPOSE 443/tcp\nEXPOSE 53/udp\n");
        assert!(out.contains("443/tcp"));
        assert!(out.contains("53/udp"));
    }
}
