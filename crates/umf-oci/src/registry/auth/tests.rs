//! Unit tests for the `auth` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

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
        serde_json::from_str(r#"{"auths":{"https://registry.example.com":{"auth":"x"}}}"#).unwrap();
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
