//! Unit tests for the `url` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;

#[test]
fn accepts_https() {
    let u = HttpsUrl::new("https://example.com/foo").unwrap();
    assert!(u.is_https());
    assert_eq!(u.authority_and_path(), "example.com/foo");
}

#[test]
fn accepts_http() {
    let u = HttpsUrl::new("http://example.com/").unwrap();
    assert!(!u.is_https());
}

#[test]
fn rejects_missing_scheme() {
    assert!(matches!(
        HttpsUrl::new("example.com").unwrap_err(),
        HttpsUrlError::MissingScheme
    ));
}

#[test]
fn rejects_ftp_scheme() {
    assert!(matches!(
        HttpsUrl::new("ftp://example.com").unwrap_err(),
        HttpsUrlError::MissingScheme
    ));
}

#[test]
fn rejects_empty_authority() {
    assert!(matches!(
        HttpsUrl::new("https://").unwrap_err(),
        HttpsUrlError::EmptyAuthority
    ));
}

#[test]
fn rejects_nul() {
    let err = HttpsUrl::new("https://e\0x.com").unwrap_err();
    assert!(matches!(err, HttpsUrlError::NulByte { offset: 9 }));
}
