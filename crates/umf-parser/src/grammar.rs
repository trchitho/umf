//! Token stream → [`Ast`].
//!
//! Hand-written recursive-descent parser. Consumes a `Vec<Token>` produced by
//! [`crate::lexer::tokenize`] and produces a [`Vec<Stage>`] wrapped in an
//! [`Ast`]. Per-directive parsing dispatches on the leading [`Keyword`].
//!
//! Error recovery is line-based: when a directive fails to parse, the parser
//! skips to the next newline and continues with the next directive, so a
//! single broken line yields one diagnostic rather than a cascade.
//!
//! Known limitations (planned follow-ups):
//!
//! - **RUN exec form** (`RUN ["a", "b"]`) is not yet handled — falls through
//!   to shell-form parsing, which will error out because the bracket isn't a
//!   valid command character.
//! - **`RUN --mount=…`** options are accepted by the lexer but currently the
//!   grammar drops them on the floor; the resulting [`Run`] has an empty
//!   `mounts` field even if mounts were declared.
//!
//! These produce a working parser for the documented examples but need
//! follow-up before secrets and exec-form `RUN` work end-to-end.

use umf_core::ast::{
    Add, AddSource, Arg, Ast, Directive, Disable, Enable, Entrypoint, EntrypointInit, Env, Expose,
    ExposeProtocol, FromArg, FromSource, Hostname, Label, Locale, Run, RunCommand, RunMount,
    RunMountKind, Shell, ShellKind, Span, Spanned, Stage, Timezone, User, Workdir,
};
use umf_core::types::{
    EnvVarName, EnvVarValue, HostnameValue, HttpsUrl, IanaTimezone, LabelKey, LabelValue,
    LocaleValue, OciReference, RecipePath, SecretId, ServiceUnitName, StageName, Username,
    ValidationError,
};

use crate::diagnostics::{self, Annotation, Diagnostic};
use crate::lexer::{Keyword, Punct, Token, TokenKind};

/// Parse a token stream into an [`Ast`].
///
/// On any error returns the accumulated [`Diagnostic`]s. A successful parse
/// returns the [`Ast`] with all stages and their directives.
///
/// # Errors
/// Returns a non-empty `Vec<Diagnostic>` when one or more directives fail to
/// parse. Error recovery is per-line: each malformed directive contributes
/// (typically) one diagnostic.
pub fn parse(source: &str, tokens: Vec<Token>) -> Result<Ast, Vec<Diagnostic>> {
    let mut parser = Parser::new(source, tokens);
    parser.parse_top();
    if parser.errors.is_empty() {
        Ok(Ast {
            stages: parser.stages,
        })
    } else {
        Err(parser.errors)
    }
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    pos: usize,
    stages: Vec<Stage>,
    errors: Vec<Diagnostic>,
}

impl<'a> Parser<'a> {
    fn new(source: &'a str, tokens: Vec<Token>) -> Self {
        Self {
            source,
            tokens,
            pos: 0,
            stages: Vec::new(),
            errors: Vec::new(),
        }
    }

    // ----- top-level / stage parsing -----

    fn parse_top(&mut self) {
        self.skip_newlines();
        while self.pos < self.tokens.len() {
            match self.parse_stage() {
                Some(stage) => self.stages.push(stage),
                None => self.recover_to_next_stage(),
            }
            self.skip_newlines();
        }
    }

    fn parse_stage(&mut self) -> Option<Stage> {
        // FROM <ref> [AS <name>]
        let from_kw = self.expect_keyword(
            Keyword::From,
            "expected FROM at start of stage",
            "every UMF stage must begin with a FROM directive",
        )?;
        let stage_start = from_kw.span.start;

        let arg_tok = self.advance_or_err(
            "expected reference after FROM",
            "FROM takes either an OCI image reference (e.g. `debian:bookworm`) or `scratch`",
        )?;
        let arg_ident = match arg_tok.kind {
            TokenKind::Ident(s) => s,
            _ => {
                self.errors.push(
                    Diagnostic::error(
                        "expected reference after FROM",
                        Annotation::new(arg_tok.span, "expected an identifier or `scratch`"),
                    )
                    .with_hint("example: `FROM debian:bookworm`"),
                );
                return None;
            }
        };
        let source = if arg_ident == "scratch" {
            FromSource::Scratch
        } else {
            let oci = self.validated(
                &arg_ident,
                arg_tok.span,
                "FROM",
                "reference",
                OciReference::new,
            )?;
            FromSource::Reference(oci)
        };

        // Optional AS <name>
        let (name, after_name_end) = if self.match_keyword(Keyword::As) {
            let name_tok = self.advance_or_err(
                "expected stage name after AS",
                "use a bare identifier — e.g. `FROM debian:bookworm AS builder`",
            )?;
            let TokenKind::Ident(name_text) = name_tok.kind else {
                self.errors.push(Diagnostic::error(
                    "expected stage name after AS",
                    Annotation::new(name_tok.span, "expected an identifier"),
                ));
                return None;
            };
            let end = name_tok.span.end;
            let name = self.validated(
                &name_text,
                name_tok.span,
                "AS",
                "stage name",
                StageName::new,
            )?;
            (Some(name), end)
        } else {
            (None, arg_tok.span.end)
        };

        let from = FromArg {
            source,
            span: Span::new(from_kw.span.start, after_name_end),
        };

        self.expect_newline_after("FROM");

        // Per-stage directives until next FROM or EOF.
        let mut directives = Vec::new();
        loop {
            self.skip_newlines();
            match self.peek_kind() {
                None | Some(TokenKind::Keyword(Keyword::From)) => break,
                _ => {
                    if let Some(d) = self.parse_directive() {
                        directives.push(d);
                    } else {
                        self.recover_to_eol();
                    }
                }
            }
        }

        let stage_end = self.last_consumed_end().max(after_name_end);
        Some(Stage {
            from,
            name,
            directives,
            span: Span::new(stage_start, stage_end),
        })
    }

    // ----- per-directive dispatch -----

    fn parse_directive(&mut self) -> Option<Directive> {
        let tok = self.peek()?.clone();
        let TokenKind::Keyword(kw) = tok.kind else {
            self.errors.push(Diagnostic::error(
                "expected a directive keyword",
                Annotation::new(tok.span, format!("found {} here", describe(&tok.kind))),
            ));
            return None;
        };
        self.advance(); // consume the keyword
        let start = tok.span.start;

        match kw {
            Keyword::From => {
                self.errors.push(Diagnostic::error(
                    "unexpected FROM inside a stage",
                    Annotation::new(tok.span, "FROM starts a new stage and cannot be nested"),
                ));
                None
            }
            Keyword::As => {
                self.errors.push(Diagnostic::error(
                    "AS is only valid in a FROM clause",
                    Annotation::new(tok.span, "remove or move into the FROM line"),
                ));
                None
            }
            Keyword::Label => self.parse_label(start),
            Keyword::Env => self.parse_env(start),
            Keyword::Arg => self.parse_arg(start),
            Keyword::Bootloader => self.removed_directive(
                tok.span,
                "BOOTLOADER",
                "set boot packaging with `LABEL org.imagilux.umf.flavor=systemd-boot|uki` instead",
            ),
            Keyword::Rootfs => self.removed_directive(
                tok.span,
                "ROOTFS",
                "add the userland with `ADD --from=<ref> / /` instead",
            ),
            Keyword::Shell => self.parse_shell(start),
            Keyword::User => self.parse_user(start),
            Keyword::Workdir => self.parse_workdir(start),
            Keyword::Run => self.parse_run(start),
            Keyword::Add => self.parse_add(start),
            Keyword::Entrypoint => self.parse_entrypoint(start),
            Keyword::Expose => self.parse_expose(start),
            Keyword::Enable => self.parse_enable(start),
            Keyword::Disable => self.parse_disable(start),
            Keyword::Hostname => self.parse_hostname(start),
            Keyword::Locale => self.parse_locale(start),
            Keyword::Timezone => self.parse_timezone(start),
        }
    }

    // ----- metadata directives -----

    fn parse_label(&mut self, start: usize) -> Option<Directive> {
        let (raw_key, raw_value, end) = self.parse_key_value("LABEL")?;
        let key = self.validated(&raw_key.value, raw_key.span, "LABEL", "key", LabelKey::new)?;
        let value = self.validated(
            &raw_value.value,
            raw_value.span,
            "LABEL",
            "value",
            LabelValue::new,
        )?;
        self.expect_newline_after("LABEL");
        Some(Directive::Label(Label {
            key,
            value,
            span: Span::new(start, end),
        }))
    }

    fn parse_env(&mut self, start: usize) -> Option<Directive> {
        let (raw_key, raw_value, end) = self.parse_key_value("ENV")?;
        let key = self.validated(&raw_key.value, raw_key.span, "ENV", "key", EnvVarName::new)?;
        let value = self.validated(
            &raw_value.value,
            raw_value.span,
            "ENV",
            "value",
            EnvVarValue::new,
        )?;
        self.expect_newline_after("ENV");
        Some(Directive::Env(Env {
            key,
            value,
            span: Span::new(start, end),
        }))
    }

    fn parse_arg(&mut self, start: usize) -> Option<Directive> {
        let name_tok = self.advance_or_err(
            "expected argument name after ARG",
            "ARG takes a name with an optional default — e.g. `ARG VERSION=1.0`",
        )?;
        let TokenKind::Ident(name_text) = name_tok.kind else {
            self.errors.push(Diagnostic::error(
                "expected argument name after ARG",
                Annotation::new(name_tok.span, "expected an identifier"),
            ));
            return None;
        };
        let name = self.validated(&name_text, name_tok.span, "ARG", "name", EnvVarName::new)?;

        let (default, end) = if self.peek_punct() == Some(Punct::Equals) {
            self.advance(); // consume =
            let val_tok = self.advance_or_err(
                "expected default value after `=`",
                "ARG default can be an identifier or quoted string",
            )?;
            let val_text = match val_tok.kind {
                TokenKind::Ident(s) | TokenKind::String(s) => s,
                TokenKind::Number(n) => n.to_string(),
                _ => {
                    self.errors.push(Diagnostic::error(
                        "expected default value",
                        Annotation::new(val_tok.span, "expected identifier, number, or string"),
                    ));
                    return None;
                }
            };
            let end = val_tok.span.end;
            let default =
                self.validated(&val_text, val_tok.span, "ARG", "default", EnvVarValue::new)?;
            (Some(default), end)
        } else {
            (None, name.span.end)
        };

        self.expect_newline_after("ARG");
        Some(Directive::Arg(Arg {
            name,
            default,
            span: Span::new(start, end),
        }))
    }

    // ----- removed directives -----

    /// A directive keyword removed in a later spec revision. Emits a migration
    /// diagnostic naming the replacement, then returns `None` so the caller
    /// recovers to end-of-line (the value tokens are skipped, not reparsed).
    fn removed_directive(
        &mut self,
        span: Span,
        name: &str,
        replacement: &str,
    ) -> Option<Directive> {
        self.errors.push(
            Diagnostic::error(
                format!("`{name}` was removed in UMF 0.5.0"),
                Annotation::new(span, "no longer a directive"),
            )
            .with_hint(replacement),
        );
        None
    }

    // ----- build-step directives -----

    fn parse_shell(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_arg("SHELL")?;
        let kind = match text.as_str() {
            "bash" => ShellKind::Bash,
            "sh" => ShellKind::Sh,
            "powershell" => ShellKind::Powershell,
            "none" => ShellKind::None,
            other => {
                self.errors.push(Diagnostic::error(
                    format!("unknown SHELL value `{other}`"),
                    Annotation::new(span, "SHELL accepts `bash`, `sh`, `powershell`, or `none`"),
                ));
                return None;
            }
        };
        self.expect_newline_after("SHELL");
        Some(Directive::Shell(Shell {
            kind,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_user(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_arg("USER")?;
        let name = self.validated(&text, span, "USER", "name", Username::new)?;
        self.expect_newline_after("USER");
        Some(Directive::User(User {
            name,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_workdir(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_arg("WORKDIR")?;
        let path = self.validated(&text, span, "WORKDIR", "path", RecipePath::new)?;
        self.expect_newline_after("WORKDIR");
        Some(Directive::Workdir(Workdir {
            path,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_run(&mut self, start: usize) -> Option<Directive> {
        // --mount options are captured into Run::mounts; other long options
        // (forward-compat) flow through into the shell command verbatim.
        let mut mounts: Vec<RunMount> = Vec::new();
        while let Some(TokenKind::LongOption { name, .. }) = self.peek_kind() {
            if name != "mount" {
                break;
            }
            let tok = self.advance()?.clone();
            if let TokenKind::LongOption { value, .. } = tok.kind {
                match value {
                    Some(v) => match parse_run_mount_value(&v, tok.span) {
                        Ok(m) => mounts.push(m),
                        Err(diag) => {
                            self.errors.push(diag);
                            return None;
                        }
                    },
                    None => {
                        self.errors.push(
                            Diagnostic::error(
                                "RUN --mount requires a value",
                                Annotation::new(
                                    tok.span,
                                    "expected --mount=type=<kind>,...",
                                ),
                            )
                            .with_hint(
                                "example: `RUN --mount=type=secret,id=k,target=/run/secrets/k cat /run/secrets/k`",
                            ),
                        );
                        return None;
                    }
                }
            }
        }

        let first = self.peek().cloned();
        let Some(first_tok) = first else {
            let span = self.eof_span();
            self.errors.push(Diagnostic::error(
                "expected command after RUN",
                Annotation::new(span, "RUN must be followed by a command"),
            ));
            return None;
        };
        if matches!(first_tok.kind, TokenKind::Newline) {
            self.errors.push(Diagnostic::error(
                "expected command after RUN",
                Annotation::new(first_tok.span, "RUN must be followed by a command"),
            ));
            return None;
        }
        let cmd_start = first_tok.span.start;
        let mut cmd_end = cmd_start;
        while let Some(tok) = self.peek() {
            if matches!(tok.kind, TokenKind::Newline) {
                break;
            }
            cmd_end = tok.span.end;
            self.advance();
        }
        // Slice from the original source rather than rebuilding from tokens —
        // preserves whitespace, quoting, and the `\\\n` line continuations
        // that shell will interpret on its own.
        let raw = self.source[cmd_start..cmd_end].to_string();
        let cmd_span = Span::new(cmd_start, cmd_end);
        self.expect_newline_after("RUN");
        Some(Directive::Run(Run {
            command: RunCommand::Shell(Spanned::new(raw, cmd_span)),
            mounts,
            span: Span::new(start, cmd_end),
        }))
    }

    fn parse_add(&mut self, start: usize) -> Option<Directive> {
        // Long options: capture --from=<stage>; drop unrecognised options so
        // forward-compatible parsing doesn't fail on future flags.
        // `--from=<stage>` roots the source in a sibling build stage. An
        // external OCI image is an OCI *source* (`ADD <image-ref> /`), not a
        // `--from`. Unrecognised long options are dropped (forward-compatible).
        let mut from: Option<Spanned<StageName>> = None;
        while let Some(TokenKind::LongOption { .. }) = self.peek_kind() {
            let tok = self.advance()?.clone();
            if let TokenKind::LongOption { name, value } = tok.kind
                && name == "from"
            {
                let Some(v) = value else {
                    self.errors.push(
                        Diagnostic::error(
                            "ADD --from requires a value",
                            Annotation::new(tok.span, "expected --from=<stage>"),
                        )
                        .with_hint("example: `ADD --from=builder /src /dst`"),
                    );
                    return None;
                };
                from = Some(self.validated(
                    &v,
                    tok.span,
                    "ADD",
                    "--from stage name",
                    StageName::new,
                )?);
            }
        }
        let src_tok = self.advance_or_err(
            "expected source after ADD",
            "ADD takes <source> <destination>",
        )?;
        let src_text = match src_tok.kind {
            TokenKind::Ident(s) | TokenKind::String(s) => s,
            _ => {
                self.errors.push(Diagnostic::error(
                    "expected source path / URL after ADD",
                    Annotation::new(src_tok.span, "expected identifier or string"),
                ));
                return None;
            }
        };
        // Classify the source by scheme and shape (see `AddSource`):
        //   oci:// | https+oci://        -> explicit OCI image
        //   http:// | https://           -> remote blob (URL)
        //   ./ ../ / ~ prefix            -> local path
        //   bare ref with :tag / @digest -> OCI image (shape heuristic)
        //   otherwise                    -> local path
        let source = if let Some(rest) = src_text
            .strip_prefix("oci://")
            .or_else(|| src_text.strip_prefix("https+oci://"))
        {
            AddSource::Oci(self.validated(
                rest,
                src_tok.span,
                "ADD",
                "OCI image reference",
                OciReference::new,
            )?)
        } else if src_text.starts_with("http://") || src_text.starts_with("https://") {
            AddSource::Url(self.validated(
                &src_text,
                src_tok.span,
                "ADD",
                "source URL",
                HttpsUrl::new,
            )?)
        } else if is_local_path(&src_text) {
            AddSource::Path(Spanned::new(src_text, src_tok.span))
        } else if looks_like_oci_ref(&src_text) {
            AddSource::Oci(self.validated(
                &src_text,
                src_tok.span,
                "ADD",
                "OCI image reference",
                OciReference::new,
            )?)
        } else {
            AddSource::Path(Spanned::new(src_text, src_tok.span))
        };

        let dst_tok = self.advance_or_err(
            "expected destination after source",
            "ADD takes <source> <destination>",
        )?;
        let dst_text = match dst_tok.kind {
            TokenKind::Ident(s) | TokenKind::String(s) => s,
            _ => {
                self.errors.push(Diagnostic::error(
                    "expected destination path after source",
                    Annotation::new(dst_tok.span, "expected identifier or string"),
                ));
                return None;
            }
        };
        let destination = self.validated(
            &dst_text,
            dst_tok.span,
            "ADD",
            "destination",
            RecipePath::new,
        )?;

        let end = destination.span.end;
        self.expect_newline_after("ADD");
        Some(Directive::Add(Add {
            source,
            destination,
            from,
            span: Span::new(start, end),
        }))
    }

    // ----- runtime-config directives -----

    fn parse_entrypoint(&mut self, start: usize) -> Option<Directive> {
        // Polymorphic per spec v0.3: keyword (systemd/openrc/none), shell-form
        // path starting with `/`, or JSON-array exec form `["argv0", ...]`.
        let first_kind = match self.peek_kind() {
            None | Some(TokenKind::Newline) => {
                let span = self.current_or_eof_span();
                self.errors.push(
                    Diagnostic::error(
                        "expected argument after ENTRYPOINT",
                        Annotation::new(span, "ENTRYPOINT requires a value"),
                    )
                    .with_hint(
                        "accepted: `systemd` | `openrc` | `none` | `/path/to/bin [args]` | `[\"argv0\", ...]`",
                    ),
                );
                return None;
            }
            Some(k) => k.clone(),
        };

        let (init, end) = match first_kind {
            TokenKind::Punct(Punct::LBracket) => self.parse_entrypoint_exec()?,
            TokenKind::Ident(s) if s.starts_with('/') => self.parse_entrypoint_shell_path(),
            TokenKind::Ident(s) => {
                let tok = self.advance()?;
                let init = match s.as_str() {
                    "systemd" => EntrypointInit::Systemd,
                    "openrc" => EntrypointInit::OpenRc,
                    "none" => EntrypointInit::None,
                    other => {
                        self.errors.push(
                            Diagnostic::error(
                                format!("unknown ENTRYPOINT value `{other}`"),
                                Annotation::new(
                                    tok.span,
                                    "ENTRYPOINT keyword must be `systemd`, `openrc`, or `none`",
                                ),
                            )
                            .with_hint(
                                "to run a binary as PID 1, use a leading `/` (e.g. `ENTRYPOINT /myapp`) or exec form `ENTRYPOINT [\"/myapp\", ...]`",
                            ),
                        );
                        return None;
                    }
                };
                (init, tok.span.end)
            }
            _ => {
                let tok = self.advance()?;
                self.errors.push(Diagnostic::error(
                    "expected ENTRYPOINT argument",
                    Annotation::new(
                        tok.span,
                        "expected `systemd`/`openrc`/`none`, a `/path`, or exec form",
                    ),
                ));
                return None;
            }
        };

        self.expect_newline_after("ENTRYPOINT");
        Some(Directive::Entrypoint(Entrypoint {
            init,
            span: Span::new(start, end),
        }))
    }

    /// Shell-form ENTRYPOINT: a leading `/path` plus optional args. Slurps the
    /// rest of the logical line as a single command string, like `RUN`.
    fn parse_entrypoint_shell_path(&mut self) -> (EntrypointInit, usize) {
        // Caller has already established that peek is an Ident starting with `/`.
        // We slurp from the current token's start to the line terminator.
        let cmd_start = self
            .peek()
            .map(|t| t.span.start)
            .unwrap_or_else(|| self.eof_span().start);
        let mut cmd_end = cmd_start;
        while let Some(tok) = self.peek() {
            if matches!(tok.kind, TokenKind::Newline) {
                break;
            }
            cmd_end = tok.span.end;
            self.advance();
        }
        let raw = self.source[cmd_start..cmd_end].to_string();
        (
            EntrypointInit::Path(Spanned::new(raw, Span::new(cmd_start, cmd_end))),
            cmd_end,
        )
    }

    /// Exec-form ENTRYPOINT: `["argv0", "argv1", ...]`. Caller has already
    /// confirmed the next token is `[`. Returns the argv vector and the span
    /// end after the closing `]`.
    fn parse_entrypoint_exec(&mut self) -> Option<(EntrypointInit, usize)> {
        let lbracket = self.advance()?; // consume `[`
        let mut argv: Vec<Spanned<String>> = Vec::new();

        // An immediate `]` is an error — empty argv is meaningless.
        if matches!(self.peek_kind(), Some(TokenKind::Punct(Punct::RBracket))) {
            let tok = self.advance()?;
            self.errors.push(Diagnostic::error(
                "ENTRYPOINT exec form requires at least one argument",
                Annotation::new(
                    Span::new(lbracket.span.start, tok.span.end),
                    "expected a quoted string before `]`",
                ),
            ));
            return None;
        }

        let end = loop {
            let tok = self.advance_or_err(
                "expected string in ENTRYPOINT exec form",
                "ENTRYPOINT exec form: [\"argv0\", \"argv1\", ...]",
            )?;
            match tok.kind {
                TokenKind::String(s) => argv.push(Spanned::new(s, tok.span)),
                _ => {
                    self.errors.push(Diagnostic::error(
                        "expected quoted string in ENTRYPOINT exec form",
                        Annotation::new(tok.span, "each argv entry must be a quoted string"),
                    ));
                    return None;
                }
            }

            let sep = self.advance_or_err(
                "expected `,` or `]` in ENTRYPOINT exec form",
                "ENTRYPOINT exec form: [\"argv0\", \"argv1\", ...]",
            )?;
            match sep.kind {
                TokenKind::Punct(Punct::Comma) => continue,
                TokenKind::Punct(Punct::RBracket) => break sep.span.end,
                _ => {
                    self.errors.push(Diagnostic::error(
                        "expected `,` or `]` in ENTRYPOINT exec form",
                        Annotation::new(sep.span, "unexpected token here"),
                    ));
                    return None;
                }
            }
        };

        Some((EntrypointInit::Exec(argv), end))
    }

    fn parse_expose(&mut self, start: usize) -> Option<Directive> {
        let port_tok = self.advance_or_err(
            "expected port number after EXPOSE",
            "EXPOSE takes `<port>/<protocol>` — e.g. `EXPOSE 80/tcp`",
        )?;
        let port = match port_tok.kind {
            TokenKind::Number(n) if n <= u64::from(u16::MAX) => n as u16,
            TokenKind::Number(n) => {
                self.errors.push(Diagnostic::error(
                    format!("port {n} out of range"),
                    Annotation::new(port_tok.span, "ports must fit in u16 (0..=65535)"),
                ));
                return None;
            }
            _ => {
                self.errors.push(Diagnostic::error(
                    "expected port number after EXPOSE",
                    Annotation::new(port_tok.span, "expected a number"),
                ));
                return None;
            }
        };

        // The lexer produces the protocol as `/tcp` (slash glued to word). Strip leading `/`.
        let proto_tok = self.advance_or_err(
            "expected `/<protocol>` after port",
            "EXPOSE syntax: `EXPOSE <port>/<protocol>`",
        )?;
        let proto_text = match proto_tok.kind {
            TokenKind::Ident(s) => s,
            _ => {
                self.errors.push(Diagnostic::error(
                    "expected `/<protocol>` after port",
                    Annotation::new(proto_tok.span, "expected `/tcp` or `/udp`"),
                ));
                return None;
            }
        };
        let stripped = proto_text.strip_prefix('/').unwrap_or(&proto_text);
        let protocol = match stripped {
            "tcp" => ExposeProtocol::Tcp,
            "udp" => ExposeProtocol::Udp,
            other => {
                self.errors.push(Diagnostic::error(
                    format!("unknown protocol `{other}`"),
                    Annotation::new(proto_tok.span, "EXPOSE accepts `/tcp` or `/udp`"),
                ));
                return None;
            }
        };

        let end = proto_tok.span.end;
        self.expect_newline_after("EXPOSE");
        Some(Directive::Expose(Expose {
            port,
            protocol,
            span: Span::new(start, end),
        }))
    }

    fn parse_enable(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_arg("ENABLE")?;
        let service = self.validated(&text, span, "ENABLE", "service", ServiceUnitName::new)?;
        self.expect_newline_after("ENABLE");
        Some(Directive::Enable(Enable {
            service,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_disable(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_arg("DISABLE")?;
        let service = self.validated(&text, span, "DISABLE", "service", ServiceUnitName::new)?;
        self.expect_newline_after("DISABLE");
        Some(Directive::Disable(Disable {
            service,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_hostname(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_or_string_arg("HOSTNAME")?;
        let hostname = self.validated(&text, span, "HOSTNAME", "value", HostnameValue::new)?;
        self.expect_newline_after("HOSTNAME");
        Some(Directive::Hostname(Hostname {
            hostname,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_locale(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_or_string_arg("LOCALE")?;
        let locale = self.validated(&text, span, "LOCALE", "value", LocaleValue::new)?;
        self.expect_newline_after("LOCALE");
        Some(Directive::Locale(Locale {
            locale,
            span: Span::new(start, span.end),
        }))
    }

    fn parse_timezone(&mut self, start: usize) -> Option<Directive> {
        let (text, span) = self.expect_ident_or_string_arg("TIMEZONE")?;
        let timezone = self.validated(&text, span, "TIMEZONE", "value", IanaTimezone::new)?;
        self.expect_newline_after("TIMEZONE");
        Some(Directive::Timezone(Timezone {
            timezone,
            span: Span::new(start, span.end),
        }))
    }

    // ----- shared helpers -----

    /// Run a newtype constructor over `raw` (the original lexed text whose
    /// source span is `token_span`) and wrap the result in [`Spanned`]. On
    /// failure pushes a [`Diagnostic`] whose primary annotation is a sub-span
    /// of `token_span` derived from the validation error's byte offset.
    fn validated<T, E: ValidationError>(
        &mut self,
        raw: &str,
        token_span: Span,
        directive: &str,
        arg_label: &str,
        constructor: impl FnOnce(String) -> Result<T, E>,
    ) -> Option<Spanned<T>> {
        match constructor(raw.to_string()) {
            Ok(v) => Some(Spanned::new(v, token_span)),
            Err(err) => {
                self.errors.push(diagnostics::from_validation_error(
                    &err, raw, token_span, directive, arg_label,
                ));
                None
            }
        }
    }

    /// Lex one `KEY=VALUE` pair and return the raw text + span for each side.
    /// The caller is responsible for running the appropriate newtype
    /// constructor on the raw strings.
    fn parse_key_value(
        &mut self,
        directive: &str,
    ) -> Option<(Spanned<String>, Spanned<String>, usize)> {
        let key_tok = self.advance_or_err(
            &format!("expected key after {directive}"),
            "syntax: `KEY=VALUE`",
        )?;
        let key_text = match key_tok.kind {
            TokenKind::Ident(s) => s,
            _ => {
                self.errors.push(Diagnostic::error(
                    format!("expected key after {directive}"),
                    Annotation::new(key_tok.span, "expected an identifier"),
                ));
                return None;
            }
        };
        let key = Spanned::new(key_text, key_tok.span);

        let eq_tok =
            self.advance_or_err("expected `=` between key and value", "syntax: `KEY=VALUE`")?;
        if !matches!(eq_tok.kind, TokenKind::Punct(Punct::Equals)) {
            self.errors.push(Diagnostic::error(
                "expected `=` between key and value",
                Annotation::new(eq_tok.span, "missing `=`"),
            ));
            return None;
        }

        let val_tok = self.advance_or_err(
            "expected value after `=`",
            "value may be an identifier, number, or quoted string",
        )?;
        let val_text = match val_tok.kind {
            TokenKind::Ident(s) | TokenKind::String(s) => s,
            TokenKind::Number(n) => n.to_string(),
            _ => {
                self.errors.push(Diagnostic::error(
                    "expected value after `=`",
                    Annotation::new(val_tok.span, "expected identifier, number, or string"),
                ));
                return None;
            }
        };
        let value = Spanned::new(val_text, val_tok.span);
        let end = value.span.end;
        Some((key, value, end))
    }

    fn expect_ident_arg(&mut self, directive: &str) -> Option<(String, Span)> {
        let tok = self.advance_or_err(
            &format!("expected argument after {directive}"),
            "see the spec for accepted values",
        )?;
        match tok.kind {
            TokenKind::Ident(s) => Some((s, tok.span)),
            _ => {
                self.errors.push(Diagnostic::error(
                    format!("expected argument after {directive}"),
                    Annotation::new(tok.span, "expected an identifier"),
                ));
                None
            }
        }
    }

    fn expect_ident_or_string_arg(&mut self, directive: &str) -> Option<(String, Span)> {
        let tok = self.advance_or_err(
            &format!("expected argument after {directive}"),
            "expected identifier or quoted string",
        )?;
        match tok.kind {
            TokenKind::Ident(s) | TokenKind::String(s) => Some((s, tok.span)),
            _ => {
                self.errors.push(Diagnostic::error(
                    format!("expected argument after {directive}"),
                    Annotation::new(tok.span, "expected identifier or quoted string"),
                ));
                None
            }
        }
    }

    // ----- low-level token helpers -----

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_kind(&self) -> Option<&TokenKind> {
        self.peek().map(|t| &t.kind)
    }

    fn peek_punct(&self) -> Option<Punct> {
        match self.peek_kind() {
            Some(TokenKind::Punct(p)) => Some(*p),
            _ => None,
        }
    }

    fn advance(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned()?;
        self.pos += 1;
        Some(tok)
    }

    fn advance_or_err(&mut self, message: &str, hint: &str) -> Option<Token> {
        match self.advance() {
            Some(tok) if !matches!(tok.kind, TokenKind::Newline) => Some(tok),
            Some(_eol) => {
                let span = self.eof_span();
                self.errors.push(
                    Diagnostic::error(message, Annotation::new(span, "unexpected end of line"))
                        .with_hint(hint),
                );
                None
            }
            None => {
                let span = self.eof_span();
                self.errors.push(
                    Diagnostic::error(message, Annotation::new(span, "unexpected end of file"))
                        .with_hint(hint),
                );
                None
            }
        }
    }

    fn match_keyword(&mut self, kw: Keyword) -> bool {
        if matches!(self.peek_kind(), Some(TokenKind::Keyword(k)) if *k == kw) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn expect_keyword(&mut self, kw: Keyword, message: &str, hint: &str) -> Option<Token> {
        match self.peek() {
            Some(tok) if matches!(tok.kind, TokenKind::Keyword(k) if k == kw) => self.advance(),
            _ => {
                let span = self.current_or_eof_span();
                self.errors
                    .push(Diagnostic::error(message, Annotation::new(span, hint)));
                None
            }
        }
    }

    fn expect_newline_after(&mut self, directive: &str) {
        if let Some(tok) = self.peek() {
            if !matches!(tok.kind, TokenKind::Newline) {
                let span = tok.span;
                self.errors.push(Diagnostic::error(
                    format!("unexpected extra arguments for {directive}"),
                    Annotation::new(span, "expected end of line"),
                ));
                self.recover_to_eol();
            }
        }
    }

    fn skip_newlines(&mut self) {
        while matches!(self.peek_kind(), Some(TokenKind::Newline)) {
            self.advance();
        }
    }

    fn recover_to_eol(&mut self) {
        while let Some(tok) = self.peek() {
            if matches!(tok.kind, TokenKind::Newline) {
                self.advance();
                return;
            }
            self.advance();
        }
    }

    fn recover_to_next_stage(&mut self) {
        while let Some(tok) = self.peek() {
            if matches!(tok.kind, TokenKind::Keyword(Keyword::From)) {
                return;
            }
            self.advance();
        }
    }

    fn current_or_eof_span(&self) -> Span {
        self.peek().map_or_else(|| self.eof_span(), |t| t.span)
    }

    fn eof_span(&self) -> Span {
        self.tokens
            .last()
            .map_or(Span::new(0, 0), |t| Span::new(t.span.end, t.span.end))
    }

    fn last_consumed_end(&self) -> usize {
        if self.pos == 0 {
            0
        } else {
            self.tokens[self.pos - 1].span.end
        }
    }
}

fn describe(kind: &TokenKind) -> &'static str {
    match kind {
        TokenKind::Keyword(_) => "a keyword",
        TokenKind::Ident(_) => "an identifier",
        TokenKind::String(_) => "a string",
        TokenKind::Number(_) => "a number",
        TokenKind::Punct(_) => "punctuation",
        TokenKind::LongOption { .. } => "a long option",
        TokenKind::Newline => "end of line",
    }
}

/// An `ADD` source is unambiguously a local path when it is `.`/`..` or starts
/// with `./`, `../`, `/`, or `~/`. Checked before the OCI-ref shape heuristic so
/// a local path containing a `:` (`./weird:name`) isn't mistaken for an image.
fn is_local_path(s: &str) -> bool {
    s == "."
        || s == ".."
        || s.starts_with("./")
        || s.starts_with("../")
        || s.starts_with('/')
        || s.starts_with("~/")
}

/// A bare `ADD` source (no scheme, not path-prefixed) is treated as an OCI image
/// reference when it carries a `:tag` or `@digest` marker. `/` alone is *not* a
/// signal: local paths contain it too. Use `oci://<ref>` for a bare-name image.
fn looks_like_oci_ref(s: &str) -> bool {
    s.contains(':') || s.contains('@')
}

/// Parse the value of a `RUN --mount=...` long option.
///
/// Accepts `type=secret,id=<id>[,target=<path>]`. Other mount kinds are not
/// yet supported and produce a diagnostic. Unknown keys inside the value are
/// silently ignored for forward compatibility.
fn parse_run_mount_value(value: &str, span: Span) -> Result<RunMount, Diagnostic> {
    let mut kind_str: Option<&str> = None;
    let mut id: Option<String> = None;
    let mut target: Option<String> = None;
    for pair in value.split(',') {
        let (key, val) = pair.split_once('=').unwrap_or((pair, ""));
        match key {
            "type" => kind_str = Some(val),
            "id" => id = Some(val.to_string()),
            "target" => target = Some(val.to_string()),
            _ => {} // forward-compat: unknown key ignored
        }
    }
    match kind_str {
        Some("secret") => {
            let id = id.ok_or_else(|| {
                Diagnostic::error(
                    "RUN --mount=type=secret requires an id",
                    Annotation::new(span, "expected id=<id>"),
                )
                .with_hint("example: `--mount=type=secret,id=signing-key`")
            })?;
            let id = SecretId::new(id.clone()).map_err(|err| {
                diagnostics::from_validation_error(&err, &id, span, "RUN --mount=type=secret", "id")
            })?;
            let target = target
                .map(|t| {
                    RecipePath::new(t.clone())
                        .map(|p| Spanned::new(p, span))
                        .map_err(|err| {
                            diagnostics::from_validation_error(
                                &err,
                                &t,
                                span,
                                "RUN --mount=type=secret",
                                "target",
                            )
                        })
                })
                .transpose()?;
            Ok(RunMount {
                kind: RunMountKind::Secret {
                    id: Spanned::new(id, span),
                    target,
                },
                span,
            })
        }
        Some(other) => Err(Diagnostic::error(
            "unsupported --mount type",
            Annotation::new(span, format!("type={other} is not yet supported")),
        )
        .with_hint("only `type=secret` is implemented in this release")),
        None => Err(Diagnostic::error(
            "RUN --mount requires type=...",
            Annotation::new(span, "expected type=<kind>"),
        )
        .with_hint("example: `--mount=type=secret,id=k`")),
    }
}
