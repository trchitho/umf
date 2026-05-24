//! Helpers shared across two or more `umf` subcommands: layout-dir
//! resolution, registry-client construction, credential-override
//! parsing, column truncation, and the byte formatters.

use std::path::PathBuf;

use oci_client::Reference;
use oci_client::client::{ClientConfig, ClientProtocol};
use umf_oci::registry::RegistryClient;
use umf_oci::registry::auth::CredentialOverride;

/// Resolve the default OCI image-layout directory.
///
/// Prefers `$XDG_CACHE_HOME/umf/oci-layout`, falling back to
/// `~/.cache/umf/oci-layout`. Returns the `$HOME not set` guidance
/// string as the `Err` so each subcommand can wrap it in its own
/// `LayoutDir(String)` error variant.
///
/// Consolidated from the per-subcommand `default_layout_dir*`
/// helpers — the bodies were byte-identical apart from the error
/// type they constructed.
pub(crate) fn default_layout_dir() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        return Ok(PathBuf::from(xdg).join("umf").join("oci-layout"));
    }
    let home = std::env::var("HOME").map_err(|_| "$HOME not set; pass --layout-dir".to_string())?;
    Ok(PathBuf::from(home)
        .join(".cache")
        .join("umf")
        .join("oci-layout"))
}

/// Failure modes for [`credential_override`]. Neutral across
/// subcommands so each can map it onto its own error enum (every
/// caller carries matching `PasswordStdinWithoutUsername` +
/// `PasswordStdin(io::Error)` variants).
pub(crate) enum CredentialError {
    /// `--password-stdin` was passed without `--username`.
    PasswordStdinWithoutUsername,
    /// Reading the password line from stdin failed.
    PasswordStdin(std::io::Error),
}

/// Translate the `--username` / `--password-stdin` flag pair into a
/// [`CredentialOverride`]. When `--username` is absent the result is the
/// `Default` override (the resolver then falls through to env vars and
/// `~/.docker/config.json`).
///
/// Consolidated from the per-subcommand `*_credential_override`
/// helpers — the bodies were identical apart from the error type.
pub(crate) fn credential_override(
    username: Option<&str>,
    password_stdin: bool,
) -> Result<CredentialOverride, CredentialError> {
    if password_stdin && username.is_none() {
        return Err(CredentialError::PasswordStdinWithoutUsername);
    }
    let Some(user) = username else {
        return Ok(CredentialOverride::default());
    };
    let password = if password_stdin {
        let mut buf = String::new();
        std::io::stdin()
            .read_line(&mut buf)
            .map_err(CredentialError::PasswordStdin)?;
        // Strip trailing newline written by interactive shells / `echo`.
        Some(buf.trim_end_matches(['\r', '\n']).to_string())
    } else {
        None
    };
    Ok(CredentialOverride {
        username: Some(user.to_string()),
        password,
    })
}

/// Build a registry client for `reference`, optionally allowing
/// plain-HTTP traffic to that registry (`--insecure-registry`).
pub(crate) fn registry_client_for(reference: &Reference, insecure: bool) -> RegistryClient {
    let registry = reference.registry().to_string();
    let cfg = if insecure {
        ClientConfig {
            protocol: ClientProtocol::HttpsExcept(vec![registry]),
            ..Default::default()
        }
    } else {
        ClientConfig::default()
    };
    RegistryClient::with_config(cfg)
}

/// Truncate `s` to `width` display columns, appending an ellipsis when
/// it overflows.
pub(crate) fn truncate_for_column(s: &str, width: usize) -> String {
    if s.len() <= width {
        s.to_string()
    } else {
        format!("{}…", &s[..width.saturating_sub(1)])
    }
}

/// Right-padded binary-unit byte formatter for the `umf inspect` table
/// (`{:>6.2}` so the layer column stays aligned; sub-KiB falls back to
/// a padded raw byte count).
pub(crate) fn human_size(bytes: i64) -> String {
    let bytes = bytes.max(0) as f64;
    const KI: f64 = 1024.0;
    const MI: f64 = KI * 1024.0;
    const GI: f64 = MI * 1024.0;
    if bytes >= GI {
        format!("{:>6.2} Gi", bytes / GI)
    } else if bytes >= MI {
        format!("{:>6.2} Mi", bytes / MI)
    } else if bytes >= KI {
        format!("{:>6.2} Ki", bytes / KI)
    } else {
        format!("{bytes:>6}  ")
    }
}

/// Binary-unit byte formatter for the `umf images` table + prune
/// report. Unpadded `{:.2}`; sub-KiB renders as `<n> B`. Kept distinct
/// from [`human_size`] because the two columns use different padding /
/// sub-KiB shapes (both are snapshot-tested).
pub(crate) fn layout_human_bytes(bytes: i64) -> String {
    layout_human_bytes_u64(bytes.max(0) as u64)
}

/// Unsigned variant of [`layout_human_bytes`] for the prune report's
/// freed-byte total.
pub(crate) fn layout_human_bytes_u64(bytes: u64) -> String {
    let b = bytes as f64;
    const KI: f64 = 1024.0;
    const MI: f64 = KI * 1024.0;
    const GI: f64 = MI * 1024.0;
    if b >= GI {
        format!("{:.2} Gi", b / GI)
    } else if b >= MI {
        format!("{:.2} Mi", b / MI)
    } else if b >= KI {
        format!("{:.2} Ki", b / KI)
    } else {
        format!("{bytes} B")
    }
}
