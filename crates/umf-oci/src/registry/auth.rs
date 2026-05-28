//! Registry credential resolution.
//!
//! Replaces hardcoded [`RegistryAuth::Anonymous`] call sites with a layered
//! lookup that reads from (in order, highest priority first):
//!
//! 1. **Explicit overrides** — passed in by the caller (e.g. `--username`
//!    + `--password-stdin` on the CLI).
//! 2. **Environment variables** — `UMF_REGISTRY_USERNAME` /
//!    `UMF_REGISTRY_PASSWORD`. Apply to every host this invocation
//!    touches; use the registry-auth config file (next layer) for
//!    per-host credentials.
//! 3. **Registry-auth config file** — `$DOCKER_CONFIG/config.json` if
//!    set, otherwise `~/.docker/config.json`. This file is the
//!    de-facto OCI ecosystem credential store: containerd, podman,
//!    buildah, skopeo all read the same shape. Reads
//!    `auths[<host>].auth` (base64 `username:password`) or the
//!    equivalent `username` + `password` pair. Falls back to the
//!    Docker Hub aliases for `docker.io` / `registry-1.docker.io`
//!    since that's the convention everyone follows.
//! 4. **Anonymous** — same default the codebase had before this
//!    resolver existed; the resolver never returns an error, only a
//!    less-privileged auth value.
//!
//! Credential helpers (`credsStore`, `credHelpers`) are not yet
//! supported. When the config references one we log a warning and
//! fall through to the next layer, so a partially-helper-configured
//! machine still works against hosts that have an inline `auths`
//! entry.

use std::env;
use std::fs;
use std::path::PathBuf;

use serde::Deserialize;
use tracing::{debug, warn};

use oci_client::secrets::RegistryAuth;

/// Username + password pair supplied out-of-band (e.g. CLI flags).
///
/// Highest-priority input to [`resolve_auth_for`].
#[derive(Clone, Default)]
pub struct CredentialOverride {
    /// Explicit username; `None` means "fall through to the next layer".
    pub username: Option<String>,
    /// Explicit password; `None` means "fall through to the next layer".
    pub password: Option<String>,
}

// Manual `Debug` that never prints the password value — only whether one is
// present — so an accidental `{:?}` / `dbg!` / tracing field / panic can't leak
// the credential. (The username is not secret and is kept for diagnostics.)
impl std::fmt::Debug for CredentialOverride {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialOverride")
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

impl CredentialOverride {
    /// Returns a [`RegistryAuth::Basic`] if both fields are set; `None`
    /// otherwise.
    fn as_basic(&self) -> Option<RegistryAuth> {
        match (&self.username, &self.password) {
            (Some(u), Some(p)) => Some(RegistryAuth::Basic(u.clone(), p.clone())),
            _ => None,
        }
    }
}

/// Resolve the [`RegistryAuth`] for `host`.
///
/// `host` is the registry host extracted from the reference (e.g.
/// `registry.bitswalk.net`, `quay.io`). When the reference carries
/// no explicit host, pass [`None`] and the resolver will treat it as
/// Docker Hub (`docker.io`) — the de-facto default registry for
/// short-form refs like `alpine:3.21`.
///
/// Never returns an error: every lookup layer falls through to
/// [`RegistryAuth::Anonymous`] if nothing matches. Errors reading
/// the on-disk auth config are logged at `warn` level and swallowed.
#[must_use]
pub fn resolve_auth_for(host: Option<&str>, override_: &CredentialOverride) -> RegistryAuth {
    if let Some(auth) = override_.as_basic() {
        debug!(host = ?host, "registry auth: using explicit override");
        return auth;
    }
    if let Some(auth) = env_auth() {
        debug!(host = ?host, "registry auth: using UMF_REGISTRY_* env vars");
        return auth;
    }
    if let Some(auth) = config_file_auth_at(config_file_path(), host) {
        debug!(host = ?host, "registry auth: using ~/.docker/config.json");
        return auth;
    }
    debug!(host = ?host, "registry auth: anonymous (no credentials found)");
    RegistryAuth::Anonymous
}

// ── Env-var layer ───────────────────────────────────────────────────────────

fn env_auth() -> Option<RegistryAuth> {
    let user = env::var("UMF_REGISTRY_USERNAME").ok()?;
    let pass = env::var("UMF_REGISTRY_PASSWORD").ok()?;
    if user.is_empty() || pass.is_empty() {
        return None;
    }
    Some(RegistryAuth::Basic(user, pass))
}

// ── On-disk auth-config layer ───────────────────────────────────────────────
//
// The file is the de-facto OCI ecosystem credential store —
// `~/.docker/config.json` historically, also read verbatim by
// containerd, podman, buildah, skopeo. The type names below reflect
// what the JSON file actually represents to us (a registry auth
// config), not the file's lineage.

/// Subset of `~/.docker/config.json` that we care about.
#[derive(Debug, Deserialize, Default)]
struct AuthConfigFile {
    #[serde(default)]
    auths: std::collections::BTreeMap<String, AuthEntry>,
    #[serde(default, rename = "credsStore")]
    creds_store: Option<String>,
    #[serde(default, rename = "credHelpers")]
    cred_helpers: std::collections::BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Default)]
struct AuthEntry {
    #[serde(default)]
    auth: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    password: Option<String>,
}

fn config_file_path() -> Option<PathBuf> {
    if let Ok(dir) = env::var("DOCKER_CONFIG") {
        if !dir.is_empty() {
            return Some(PathBuf::from(dir).join("config.json"));
        }
    }
    let home = env::var_os("HOME").map(PathBuf::from)?;
    Some(home.join(".docker").join("config.json"))
}

fn config_file_auth_at(path: Option<PathBuf>, host: Option<&str>) -> Option<RegistryAuth> {
    let path = path?;
    if !path.is_file() {
        return None;
    }
    let body = match fs::read_to_string(&path) {
        Ok(b) => b,
        Err(err) => {
            warn!(?err, path = %path.display(), "failed to read registry auth config");
            return None;
        }
    };
    let config: AuthConfigFile = match serde_json::from_str(&body) {
        Ok(c) => c,
        Err(err) => {
            warn!(?err, path = %path.display(), "failed to parse registry auth config");
            return None;
        }
    };

    let key = pick_auth_key(&config, host)?;

    // Inline credential helper takes precedence over the global one
    // — but we don't support either yet. Warn so the operator knows
    // we're falling through to the next layer.
    if config.cred_helpers.contains_key(&key) {
        warn!(host = %key, "credential helper not yet supported; falling back");
        return None;
    }
    if !config.auths.contains_key(&key) && config.creds_store.is_some() {
        warn!(host = %key, "credsStore not yet supported; falling back");
        return None;
    }

    let entry = config.auths.get(&key)?;
    if let Some(b64) = &entry.auth {
        if let Some(auth) = parse_b64_auth(b64) {
            return Some(auth);
        }
    }
    if let (Some(u), Some(p)) = (&entry.username, &entry.password) {
        return Some(RegistryAuth::Basic(u.clone(), p.clone()));
    }
    None
}

/// Pick the entry key from the auth config that best matches `host`.
///
/// Tries (in order): the host verbatim, `https://<host>`, `https://<host>/v1/`,
/// `http://<host>`. For Docker Hub (`docker.io`, `registry-1.docker.io`,
/// `index.docker.io`) also tries the historical `https://index.docker.io/v1/`
/// key that `docker login` writes by default.
fn pick_auth_key(config: &AuthConfigFile, host: Option<&str>) -> Option<String> {
    let host = host.unwrap_or("docker.io");
    let candidates: Vec<String> = if is_docker_hub(host) {
        vec![
            "https://index.docker.io/v1/".to_string(),
            "index.docker.io".to_string(),
            "registry-1.docker.io".to_string(),
            "docker.io".to_string(),
            host.to_string(),
        ]
    } else {
        vec![
            host.to_string(),
            format!("https://{host}"),
            format!("https://{host}/v1/"),
            format!("http://{host}"),
        ]
    };
    for key in &candidates {
        if config.auths.contains_key(key) || config.cred_helpers.contains_key(key) {
            return Some(key.clone());
        }
    }
    // Final fallback: when only a global `credsStore` is configured, return
    // the canonical host so the caller can emit the warning above.
    if config.creds_store.is_some() {
        return Some(
            candidates
                .into_iter()
                .next()
                .unwrap_or_else(|| host.to_string()),
        );
    }
    None
}

const fn is_docker_hub(host: &str) -> bool {
    matches!(
        host.as_bytes(),
        b"docker.io" | b"registry-1.docker.io" | b"index.docker.io"
    )
}

// ── Base64 decode for the `auth` field ──────────────────────────────────────
//
// The `auth` field is the standard-alphabet base64 of `username:password`.
// We decode a minimal subset here to avoid pulling a base64 crate into
// `umf-builder`'s dep graph.

fn parse_b64_auth(b64: &str) -> Option<RegistryAuth> {
    let decoded = base64_decode(b64.trim())?;
    let s = std::str::from_utf8(&decoded).ok()?;
    let (u, p) = s.split_once(':')?;
    if u.is_empty() {
        return None;
    }
    Some(RegistryAuth::Basic(u.to_string(), p.to_string()))
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let cleaned: String = input.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = cleaned.as_bytes();
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    // Length must be multiple of 4 (with padding) — or accept un-padded forms.
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in bytes {
        if b == b'=' {
            break;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn override_short_circuits_other_layers() {
        let ov = CredentialOverride {
            username: Some("u".to_string()),
            password: Some("p".to_string()),
        };
        match resolve_auth_for(Some("any.example.com"), &ov) {
            RegistryAuth::Basic(u, p) => {
                assert_eq!(u, "u");
                assert_eq!(p, "p");
            }
            other => panic!("expected Basic, got {other:?}"),
        }
    }

    #[test]
    fn override_with_only_username_falls_through() {
        let ov = CredentialOverride {
            username: Some("u".to_string()),
            password: None,
        };
        assert!(ov.as_basic().is_none());
    }

    #[test]
    fn base64_decodes_simple_creds() {
        // user:pass
        let decoded = base64_decode("dXNlcjpwYXNz").unwrap();
        assert_eq!(decoded, b"user:pass");
    }

    #[test]
    fn base64_decodes_with_padding() {
        // foo:bar
        let decoded = base64_decode("Zm9vOmJhcg==").unwrap();
        assert_eq!(decoded, b"foo:bar");
    }

    #[test]
    fn base64_rejects_invalid_char() {
        assert!(base64_decode("inv*lid==").is_none());
    }

    #[test]
    fn parse_b64_auth_round_trips() {
        let auth = parse_b64_auth("dXNlcjpwYXNz").unwrap();
        match auth {
            RegistryAuth::Basic(u, p) => {
                assert_eq!(u, "user");
                assert_eq!(p, "pass");
            }
            other => panic!("expected Basic, got {other:?}"),
        }
    }

    #[test]
    fn parse_b64_auth_rejects_empty_user() {
        assert!(parse_b64_auth("OnBhc3M=").is_none()); // ":pass"
    }

    #[test]
    fn docker_hub_aliases_match() {
        assert!(is_docker_hub("docker.io"));
        assert!(is_docker_hub("registry-1.docker.io"));
        assert!(is_docker_hub("index.docker.io"));
        assert!(!is_docker_hub("ghcr.io"));
    }

    #[test]
    fn config_file_auth_reads_known_host() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let body = serde_json::json!({
            "auths": {
                "registry.example.com": {
                    "auth": "dXNlcjpwYXNz"  // user:pass
                }
            }
        });
        fs::write(&path, body.to_string()).unwrap();
        match config_file_auth_at(Some(path), Some("registry.example.com")) {
            Some(RegistryAuth::Basic(u, p)) => {
                assert_eq!(u, "user");
                assert_eq!(p, "pass");
            }
            other => panic!("expected Basic, got {other:?}"),
        }
    }

    #[test]
    fn config_file_auth_missing_host_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        fs::write(&path, r#"{"auths": {}}"#).unwrap();
        assert!(config_file_auth_at(Some(path), Some("other.example.com")).is_none());
    }

    #[test]
    fn config_file_auth_reads_username_password_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let body = serde_json::json!({
            "auths": {
                "registry.example.com": {
                    "username": "alice",
                    "password": "secret"
                }
            }
        });
        fs::write(&path, body.to_string()).unwrap();
        match config_file_auth_at(Some(path), Some("registry.example.com")) {
            Some(RegistryAuth::Basic(u, p)) => {
                assert_eq!(u, "alice");
                assert_eq!(p, "secret");
            }
            other => panic!("expected Basic, got {other:?}"),
        }
    }

    #[test]
    fn config_file_auth_resolves_via_https_alias() {
        // Docker historically writes `https://registry/v1/` instead of the
        // bare host.
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let body = serde_json::json!({
            "auths": {
                "https://registry.example.com/v1/": {
                    "auth": "dXNlcjpwYXNz"
                }
            }
        });
        fs::write(&path, body.to_string()).unwrap();
        assert!(config_file_auth_at(Some(path), Some("registry.example.com")).is_some());
    }

    #[test]
    fn config_file_auth_handles_unsupported_creds_store() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("config.json");
        let body = serde_json::json!({
            "credsStore": "osxkeychain",
            "auths": {}
        });
        fs::write(&path, body.to_string()).unwrap();
        // No inline auth + unsupported creds helper → fall through to None
        assert!(config_file_auth_at(Some(path), Some("registry.example.com")).is_none());
    }

    #[test]
    fn pick_auth_key_prefers_https_form() {
        let config: AuthConfigFile =
            serde_json::from_str(r#"{"auths":{"https://registry.example.com":{"auth":"x"}}}"#)
                .unwrap();
        // The host bare form is tried first; when it doesn't match, the
        // `https://` form is tried second.
        assert_eq!(
            pick_auth_key(&config, Some("registry.example.com")),
            Some("https://registry.example.com".to_string())
        );
    }

    #[test]
    fn credential_override_debug_redacts_password() {
        let creds = CredentialOverride {
            username: Some("alice".to_string()),
            password: Some("super-secret-token".to_string()),
        };
        let rendered = format!("{creds:?}");
        assert!(
            !rendered.contains("super-secret-token"),
            "password value must never appear in Debug output: {rendered}"
        );
        assert!(
            rendered.contains("redacted"),
            "should mark the password redacted"
        );
        assert!(
            rendered.contains("alice"),
            "username is not secret and should remain for diagnostics"
        );
    }
}
