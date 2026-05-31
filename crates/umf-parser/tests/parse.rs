//! End-to-end parser tests: source string → [`umf_core::ast::Ast`].
//!
//! These exercise the full lexer + grammar pipeline through
//! [`umf_parser::parse`], with the documented examples as fixtures.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use umf_core::ast::{AddSource, Directive, EntrypointInit, ExposeProtocol, FromSource};
use umf_parser::parse;

#[test]
fn minimal_scratch_stage() {
    let src = "FROM scratch\n";
    let ast = parse(src).expect("parse should succeed");
    assert_eq!(ast.stages.len(), 1);
    assert!(matches!(ast.stages[0].from.source, FromSource::Scratch));
    assert!(ast.stages[0].name.is_none());
    assert!(ast.stages[0].directives.is_empty());
}

#[test]
fn from_image_reference() {
    let src = "FROM debian:bookworm\n";
    let ast = parse(src).expect("parse should succeed");
    match &ast.stages[0].from.source {
        FromSource::Reference(r) => assert_eq!(r.value.as_str(), "debian:bookworm"),
        FromSource::Scratch => panic!("expected reference"),
    }
}

#[test]
fn from_with_as_stage_name() {
    let src = "FROM debian:bookworm AS builder\n";
    let ast = parse(src).expect("parse should succeed");
    let name = ast.stages[0].name.as_ref().expect("AS should be parsed");
    assert_eq!(name.value.as_str(), "builder");
}

#[test]
fn simple_container_build() {
    let src = "\
FROM alpine:3.21
ENTRYPOINT none
RUN apk add --no-cache nginx
ADD nginx.conf /etc/nginx/nginx.conf
EXPOSE 80/tcp
";
    let ast = parse(src).expect("parse should succeed");
    assert_eq!(ast.stages.len(), 1);
    assert_eq!(ast.stages[0].directives.len(), 4);
}

#[test]
fn full_bootable_build_with_all_directive_groups() {
    let src = "\
FROM imagilux/kernel-linux:7.0
LABEL org.imagilux.umf.flavor=systemd-boot
ADD myorg-base:1.0 /
ENTRYPOINT systemd

LABEL org.imagilux.umf.author=test
LABEL org.imagilux.umf.name=webserver

RUN apt-get update && apt-get install -y nginx
ADD nginx.conf /etc/nginx/nginx.conf
EXPOSE 80/tcp
EXPOSE 443/tcp
ENABLE nginx.service

HOSTNAME webserver
TIMEZONE Europe/Paris
";
    let ast = parse(src).expect("parse should succeed");
    assert_eq!(ast.stages.len(), 1);
    let stage = &ast.stages[0];

    let mut rootfs_add_seen = false;
    let mut flavor_label_seen = false;
    let mut entrypoint_seen = false;
    let mut expose_tcp_count = 0;
    for d in &stage.directives {
        match d {
            Directive::Add(a) => {
                if let AddSource::Oci(r) = &a.source {
                    assert_eq!(r.value.as_str(), "myorg-base:1.0");
                    rootfs_add_seen = true;
                }
            }
            Directive::Label(l) if l.key.value.as_str() == "org.imagilux.umf.flavor" => {
                assert_eq!(l.value.value.as_str(), "systemd-boot");
                flavor_label_seen = true;
            }
            Directive::Entrypoint(e) => {
                assert!(matches!(e.init, EntrypointInit::Systemd));
                entrypoint_seen = true;
            }
            Directive::Expose(e) if e.protocol == ExposeProtocol::Tcp => {
                expose_tcp_count += 1;
            }
            _ => {}
        }
    }
    assert!(rootfs_add_seen, "ADD <oci-ref> rootfs should be parsed");
    assert!(flavor_label_seen, "flavor LABEL should be parsed");
    assert!(entrypoint_seen, "ENTRYPOINT should be parsed");
    assert_eq!(expose_tcp_count, 2, "two EXPOSE …/tcp expected");
    // FROM is the kernel reference under the new spec.
    match &stage.from.source {
        FromSource::Reference(r) => assert_eq!(r.value.as_str(), "imagilux/kernel-linux:7.0"),
        FromSource::Scratch => panic!("expected FROM reference, not scratch"),
    }
}

#[test]
fn appliance_pattern_shell_form() {
    let src = "\
FROM imagilux/kernel-linux:7.0
LABEL org.imagilux.umf.flavor=uki
ENTRYPOINT /myapp

ADD myapp /myapp
";
    let ast = parse(src).expect("parse should succeed");
    let init = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Entrypoint(e) => Some(&e.init),
            _ => None,
        })
        .expect("ENTRYPOINT present");
    match init {
        EntrypointInit::Path(s) => assert_eq!(s.value, "/myapp"),
        other => panic!("expected Path entrypoint, got {other:?}"),
    }
}

#[test]
fn entrypoint_exec_form_argv() {
    let src = "\
FROM alpine:3.21
ENTRYPOINT [\"/usr/sbin/nginx\", \"-g\", \"daemon off;\"]
";
    let ast = parse(src).expect("parse should succeed");
    let init = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Entrypoint(e) => Some(&e.init),
            _ => None,
        })
        .expect("ENTRYPOINT present");
    match init {
        EntrypointInit::Exec(argv) => {
            let argv_values: Vec<&str> = argv.iter().map(|a| a.value.as_str()).collect();
            assert_eq!(argv_values, vec!["/usr/sbin/nginx", "-g", "daemon off;"]);
        }
        other => panic!("expected Exec entrypoint, got {other:?}"),
    }
}

#[test]
fn entrypoint_path_with_args_preserves_command_string() {
    // Shell-form ENTRYPOINT slurps the whole rest-of-line as a single command,
    // like RUN — args after the binary path stay in one preserved string.
    let src = "FROM alpine:3.21\nENTRYPOINT /usr/sbin/nginx --some-flag value\n";
    let ast = parse(src).expect("parse should succeed");
    let init = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Entrypoint(e) => Some(&e.init),
            _ => None,
        })
        .expect("ENTRYPOINT present");
    match init {
        EntrypointInit::Path(s) => assert_eq!(s.value, "/usr/sbin/nginx --some-flag value"),
        other => panic!("expected Path entrypoint, got {other:?}"),
    }
}

#[test]
fn entrypoint_keyword_binary_is_rejected() {
    // `binary` is no longer a keyword — only systemd/openrc/none keywords are
    // valid, with leading-`/` paths for direct binary execution.
    let src = "FROM scratch\nENTRYPOINT binary\n";
    let result = parse(src);
    assert!(result.is_err(), "bare `binary` keyword must error");
}

#[test]
fn entrypoint_exec_empty_is_rejected() {
    let src = "FROM alpine:3.21\nENTRYPOINT []\n";
    let result = parse(src);
    assert!(result.is_err(), "empty exec form must error");
}

#[test]
fn multi_stage_with_named_stage() {
    let src = "\
FROM debian:bookworm AS builder
RUN make

FROM scratch
ADD --from=builder /app /app
";
    let ast = parse(src).expect("parse should succeed");
    assert_eq!(ast.stages.len(), 2);
    assert_eq!(
        ast.stages[0]
            .name
            .as_ref()
            .expect("first stage named")
            .value
            .as_str(),
        "builder"
    );
    assert!(ast.stages[1].name.is_none());

    // ADD --from=builder is captured on Add::from
    let add = ast.stages[1]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present in second stage");
    let from = add.from.as_ref().expect("--from should be captured");
    assert_eq!(from.value.as_str(), "builder");
    assert_eq!(add.source.as_str(), "/app");
    assert_eq!(add.destination.value.as_str(), "/app");
}

#[test]
fn add_without_from_has_no_from() {
    let src = "FROM debian:bookworm\nADD ./src /work\n";
    let ast = parse(src).expect("parse should succeed");
    let add = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present");
    assert!(add.from.is_none());
}

#[test]
fn add_oci_ref_source_is_oci() {
    // A ref-shaped bare source (a `:tag`) is an external OCI image — the rootfs
    // mechanism, replacing the removed ROOTFS directive. No `--from` needed.
    let src = "FROM imagilux/kernel-linux:7.0\nADD imagilux/rootfs:v7.0 /\n";
    let ast = parse(src).expect("parse should succeed");
    let add = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present");
    match &add.source {
        AddSource::Oci(r) => assert_eq!(r.value.as_str(), "imagilux/rootfs:v7.0"),
        other => panic!("expected OCI source, got {other:?}"),
    }
    assert!(add.from.is_none(), "a bare OCI source carries no --from");
}

#[test]
fn add_source_scheme_and_path_discrimination() {
    // `oci://` (and `https+oci://`) force an OCI source; a `./`-prefixed source
    // is a local path even though the OCI heuristic would otherwise fire.
    let ast = parse(
        "FROM scratch\nADD oci://alpine:3.21 /\nADD ./local:weird /etc/x\nADD https://h/x.tar.gz /opt\n",
    )
    .expect("parse should succeed");
    let adds: Vec<_> = ast.stages[0]
        .directives
        .iter()
        .filter_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .collect();
    assert!(matches!(adds[0].source, AddSource::Oci(_)), "oci:// → Oci");
    assert!(
        matches!(adds[1].source, AddSource::Path(_)),
        "./ prefix → Path even with a colon",
    );
    assert!(
        matches!(adds[2].source, AddSource::Url(_)),
        "https:// → Url"
    );
}

#[test]
fn add_from_without_value_is_an_error() {
    // `--from` alone (no value) should produce a diagnostic, not silently
    // succeed.
    let src = "FROM debian:bookworm\nADD --from /a /b\n";
    let result = parse(src);
    assert!(result.is_err(), "ADD --from without a value must error");
}

#[test]
fn run_mount_secret_is_captured() {
    let src = "\
FROM debian:bookworm
RUN --mount=type=secret,id=signing-key,target=/run/secrets/sk cat /run/secrets/sk
";
    let ast = parse(src).expect("parse should succeed");
    let run = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Run(r) => Some(r),
            _ => None,
        })
        .expect("RUN present");
    assert_eq!(run.mounts.len(), 1, "secret mount captured");
    use umf_core::ast::RunMountKind;
    let RunMountKind::Secret { id, target } = &run.mounts[0].kind;
    assert_eq!(id.value.as_str(), "signing-key");
    assert_eq!(
        target.as_ref().map(|t| t.value.as_str()),
        Some("/run/secrets/sk")
    );
}

#[test]
fn run_mount_secret_target_optional() {
    let src = "FROM debian:bookworm\nRUN --mount=type=secret,id=k cat /run/secrets/k\n";
    let ast = parse(src).expect("parse should succeed");
    let run = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Run(r) => Some(r),
            _ => None,
        })
        .expect("RUN present");
    use umf_core::ast::RunMountKind;
    let RunMountKind::Secret { id, target } = &run.mounts[0].kind;
    assert_eq!(id.value.as_str(), "k");
    assert!(target.is_none());
}

#[test]
fn run_mount_unsupported_type_errors() {
    let src = "FROM debian:bookworm\nRUN --mount=type=cache,id=apt apt update\n";
    let result = parse(src);
    assert!(result.is_err(), "unsupported mount type must error");
}

#[test]
fn run_mount_secret_without_id_errors() {
    let src = "FROM debian:bookworm\nRUN --mount=type=secret cat\n";
    let result = parse(src);
    assert!(result.is_err(), "secret mount without id must error");
}

#[test]
fn line_continuation_makes_one_directive() {
    let src = "FROM debian:bookworm\nRUN apt-get update && \\\n    apt-get install -y nginx\n";
    let ast = parse(src).expect("parse should succeed");
    assert_eq!(ast.stages[0].directives.len(), 1);
    let run = match &ast.stages[0].directives[0] {
        Directive::Run(r) => r,
        _ => panic!("expected RUN"),
    };
    match &run.command {
        umf_core::ast::RunCommand::Shell(s) => assert!(s.value.contains("apt-get install")),
        umf_core::ast::RunCommand::Exec(_) => panic!("expected shell form"),
    }
}

#[test]
fn comments_are_skipped() {
    let src = "\
# top-level comment
FROM scratch
# another comment between directives
ENTRYPOINT systemd
";
    let ast = parse(src).expect("parse should succeed");
    assert_eq!(ast.stages.len(), 1);
    assert_eq!(ast.stages[0].directives.len(), 1);
}

#[test]
fn unknown_directive_keyword_is_an_error() {
    let src = "FROM scratch\nFOOBAR something\n";
    let result = parse(src);
    assert!(result.is_err(), "FOOBAR should not lex as a Keyword");
    let diags = result.expect_err("expected errors");
    assert!(!diags.is_empty());
}

#[test]
fn missing_from_is_an_error() {
    let src = "RUN echo hi\n";
    let result = parse(src);
    assert!(result.is_err());
}

// ── Strongly-typed-argument negative cases ──────────────────────────────────
//
// These exercise the umf-core::types newtypes through the parser pipeline,
// confirming that each malformed value (a) produces a Diagnostic, and (b)
// the sub-span points at the offending byte. Sub-span verification is done
// against the absolute byte offset inside the source string.

fn first_diag(src: &str) -> umf_parser::diagnostics::Diagnostic {
    parse(src)
        .expect_err("expected diagnostics for malformed input")
        .into_iter()
        .next()
        .expect("at least one diagnostic")
}

#[test]
fn label_key_leading_digit_diagnostic_points_at_digit() {
    // The `2` in `2bad` is at byte offset 18 in the source.
    let src = "FROM scratch\nLABEL 2bad=foo\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("LABEL"));
    let pos = src.find('2').unwrap();
    assert_eq!(diag.primary.span.start, pos);
    assert_eq!(diag.primary.span.end, pos + 1);
}

#[test]
fn label_key_trailing_dot_is_rejected() {
    let src = "FROM scratch\nLABEL foo.=bar\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("LABEL"));
}

#[test]
fn env_var_name_leading_digit_is_rejected() {
    let src = "FROM scratch\nENV 2PATH=/x\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("ENV"));
    let pos = src.find('2').unwrap();
    assert_eq!(diag.primary.span.start, pos);
}

#[test]
fn env_var_name_dash_is_rejected() {
    let src = "FROM scratch\nENV BAD-NAME=x\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("ENV"));
}

#[test]
fn arg_name_leading_digit_is_rejected() {
    let src = "FROM scratch\nARG 1VERSION=1\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("ARG"));
}

#[test]
fn stage_name_leading_digit_is_rejected() {
    let src = "FROM scratch AS 1stage\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("AS"));
}

#[test]
fn add_from_invalid_stage_name_is_rejected() {
    let src = "FROM debian:bookworm AS builder\n\nFROM scratch\nADD --from=bad.name /a /b\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("ADD"));
}

#[test]
fn user_invalid_leading_char_is_rejected() {
    let src = "FROM scratch\nUSER Nginx\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("USER"));
}

#[test]
fn user_empty_group_is_rejected() {
    let src = "FROM scratch\nUSER nginx:\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("USER"));
}

#[test]
fn enable_unknown_unit_suffix_is_rejected() {
    let src = "FROM scratch\nENABLE nginx.serivce\n";
    let diag = first_diag(src);
    assert!(
        diag.message.contains("ENABLE"),
        "got message: {}",
        diag.message
    );
}

#[test]
fn enable_invalid_char_is_rejected() {
    let src = "FROM scratch\nENABLE bad!name\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("ENABLE"));
}

#[test]
fn secret_id_invalid_char_is_rejected() {
    let src = "FROM debian:bookworm\nRUN --mount=type=secret,id=bad/id cat /dev/null\n";
    let diag = first_diag(src);
    assert!(
        diag.message.contains("secret") || diag.message.contains("id"),
        "got: {}",
        diag.message
    );
}

// ── Path / OCI ref / URL negative tests (PR2) ────────────────────────────────

#[test]
fn workdir_relative_path_is_accepted() {
    // Permissive: a relative WORKDIR is joined against the previous
    // WORKDIR (or `/` if none). The parser preserves the spelling verbatim;
    // the join is the builder's job.
    let src = "FROM scratch\nWORKDIR relative/path\n";
    let ast = parse(src).expect("relative WORKDIR should parse");
    let wd = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Workdir(w) => Some(w),
            _ => None,
        })
        .expect("WORKDIR present");
    assert_eq!(wd.path.value.as_str(), "relative/path");
}

#[test]
fn workdir_double_slash_is_accepted() {
    // Permissive: `//` runs are tolerated and preserved verbatim.
    let src = "FROM scratch\nWORKDIR /etc//foo\n";
    let ast = parse(src).expect("`//` WORKDIR should parse");
    let wd = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Workdir(w) => Some(w),
            _ => None,
        })
        .expect("WORKDIR present");
    assert_eq!(wd.path.value.as_str(), "/etc//foo");
}

#[test]
fn workdir_trailing_slash_is_accepted() {
    // Permissive: a trailing `/` is allowed and preserved verbatim.
    let src = "FROM scratch\nWORKDIR /etc/\n";
    let ast = parse(src).expect("trailing-slash WORKDIR should parse");
    let wd = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Workdir(w) => Some(w),
            _ => None,
        })
        .expect("WORKDIR present");
    assert_eq!(wd.path.value.as_str(), "/etc/");
}

#[test]
fn add_destination_relative_is_accepted() {
    // Permissive: a relative destination is resolved against the
    // current WORKDIR. The parser preserves the spelling verbatim.
    let src = "FROM scratch\nADD ./foo bar/baz\n";
    let ast = parse(src).expect("relative ADD destination should parse");
    let add = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present");
    assert_eq!(add.destination.value.as_str(), "bar/baz");
}

#[test]
fn add_destination_trailing_slash_is_preserved() {
    // A trailing `/` on ADD/COPY forces directory semantics. We preserve
    // the slash verbatim so that signal survives.
    let src = "FROM scratch\nADD https://example.com/x.tar.gz /opt/\n";
    let ast = parse(src).expect("trailing-slash ADD destination should parse");
    let add = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present");
    assert_eq!(add.destination.value.as_str(), "/opt/");
    assert!(add.destination.value.has_trailing_slash());
}

#[test]
fn add_url_valid_is_accepted_as_url_variant() {
    let src = "FROM scratch\nADD https://example.com/file.tar.gz /opt/file.tar.gz\n";
    let ast = parse(src).expect("https URL should parse");
    let add = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present");
    use umf_core::ast::AddSource;
    assert!(matches!(add.source, AddSource::Url(_)));
}

#[test]
fn add_local_path_is_path_variant() {
    let src = "FROM scratch\nADD ./local.txt /opt/local.txt\n";
    let ast = parse(src).expect("local path should parse");
    let add = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Add(a) => Some(a),
            _ => None,
        })
        .expect("ADD present");
    use umf_core::ast::AddSource;
    assert!(matches!(add.source, AddSource::Path(_)));
}

#[test]
fn from_uppercase_repository_is_rejected() {
    let src = "FROM Alpine:3.21\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("FROM"));
}

#[test]
fn from_empty_tag_is_rejected() {
    let src = "FROM alpine:\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("FROM"));
}

#[test]
fn from_with_host_and_port_is_accepted() {
    let src = "FROM quay.io:5000/imagilux/k:7.0\n";
    let ast = parse(src).expect("registry/host:port/path:tag should parse");
    if let FromSource::Reference(r) = &ast.stages[0].from.source {
        // OciReference is a validated newtype — the host:port/path:tag form is
        // accepted and preserved verbatim (decomposition lives downstream).
        assert_eq!(r.value.as_str(), "quay.io:5000/imagilux/k:7.0");
    } else {
        panic!("expected Reference");
    }
}

#[test]
fn rootfs_directive_is_removed() {
    // `ROOTFS` was removed in 0.5.0; the parser emits a migration diagnostic
    // pointing at the `ADD --from=<ref> / /` replacement.
    let src = "FROM scratch\nROOTFS alpine:3.21\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("ROOTFS"));
    assert!(diag.message.contains("removed"));
}

#[test]
fn secret_target_relative_path_is_accepted() {
    // BuildKit accepts a relative target for `--mount=type=secret`,
    // resolving it against the build's WORKDIR. We accept the same.
    let src = "FROM debian:bookworm\nRUN --mount=type=secret,id=k,target=relative cat foo\n";
    let ast = parse(src).expect("relative secret target should parse");
    let run = ast.stages[0]
        .directives
        .iter()
        .find_map(|d| match d {
            Directive::Run(r) => Some(r),
            _ => None,
        })
        .expect("RUN present");
    use umf_core::ast::RunMountKind;
    let RunMountKind::Secret { target, .. } = &run.mounts[0].kind;
    let target = target.as_ref().expect("target present");
    assert_eq!(target.value.as_str(), "relative");
}

// ── Hostname / locale / timezone negative tests (PR3) ────────────────────────

#[test]
fn hostname_leading_dash_is_rejected() {
    let src = "FROM scratch\nHOSTNAME -bad\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("HOSTNAME"));
}

#[test]
fn hostname_underscore_is_rejected() {
    let src = "FROM scratch\nHOSTNAME web_server\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("HOSTNAME"));
}

#[test]
fn hostname_numeric_top_label_is_rejected() {
    let src = "FROM scratch\nHOSTNAME foo.123\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("HOSTNAME"));
}

#[test]
fn locale_uppercase_language_is_rejected() {
    let src = "FROM scratch\nLOCALE EN_US.UTF-8\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("LOCALE"));
}

#[test]
fn locale_lowercase_territory_is_rejected() {
    let src = "FROM scratch\nLOCALE en_us.UTF-8\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("LOCALE"));
}

#[test]
fn timezone_leading_digit_is_rejected() {
    let src = "FROM scratch\nTIMEZONE 1Europe/Paris\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("TIMEZONE"));
}

#[test]
fn timezone_double_slash_is_rejected() {
    let src = "FROM scratch\nTIMEZONE Europe//Paris\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("TIMEZONE"));
}

#[test]
fn locale_c_is_accepted() {
    let src = "FROM scratch\nLOCALE C\n";
    parse(src).expect("`C` locale should parse");
}

#[test]
fn timezone_utc_is_accepted() {
    let src = "FROM scratch\nTIMEZONE UTC\n";
    parse(src).expect("`UTC` timezone should parse");
}

#[test]
fn bootloader_directive_is_removed() {
    // `BOOTLOADER` was removed in 0.5.0; packaging is now a flavor LABEL, so
    // the parser emits a migration diagnostic.
    let src = "FROM imagilux/kernel-linux:7.0\nBOOTLOADER none\nENTRYPOINT /app\n";
    let diag = first_diag(src);
    assert!(diag.message.contains("BOOTLOADER"));
    assert!(diag.message.contains("removed"));
}

#[test]
fn multibyte_utf8_in_failing_directive_does_not_panic() {
    // Regression: a non-ASCII byte inside a word that fails newtype validation
    // makes the validator report a *byte* offset that can land inside a
    // multi-byte UTF-8 sequence. Diagnostic construction must snap to a char
    // boundary instead of panicking on a non-boundary `&str` slice — a parser
    // must never crash on malformed input. `FROM café` is the original
    // reproducer (the offset lands inside 'é').
    assert!(
        parse("FROM café\n").is_err(),
        "non-ASCII OCI reference should yield diagnostics, not panic"
    );

    // Other directives carrying non-ASCII bytes — none may panic, regardless of
    // whether they parse or error.
    for src in [
        "FROM scratch\nHOSTNAME nö\n",
        "FROM scratch\nLABEL clé=value\n",
        "FROM scratch\nENV clé=value\n",
        "RUN café\n",
    ] {
        let _ = parse(src);
    }
}
