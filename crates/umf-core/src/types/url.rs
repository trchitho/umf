//! URL-class newtypes — currently a permissive `HttpsUrl` used as the
//! `Url` variant of [`crate::types::AddSource`].
//!
//! The validator here is intentionally minimal: it checks the scheme,
//! requires a non-empty authority, and forbids embedded NUL bytes. A full
//! URL parser is deliberately avoided so that `umf-core` stays dependency-light;
//! anything beyond what we catch is surfaced later by the builder's HTTP client.

use std::fmt;

use thiserror::Error;

use super::ValidationError;

/// An HTTP / HTTPS URL used by `ADD <url> <dst>`.
///
/// Validation:
/// - Begins with `http://` or `https://`.
/// - Has at least one non-empty character after the scheme.
/// - No NUL byte.
///
/// Full URL grammar (percent encoding, IPv6 brackets, query strings) is
/// not enforced — the HTTP client doing the fetch is the source of truth.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HttpsUrl {
    raw: String,
    /// Byte offset of the start of the authority (after `://`).
    authority_start: usize,
    /// True if the scheme is `https`.
    https: bool,
}

impl HttpsUrl {
    /// Parse and validate an HTTP/HTTPS URL.
    ///
    /// # Errors
    /// Returns an [`HttpsUrlError`] when the input is missing the scheme,
    /// has an empty authority, or contains a NUL byte.
    pub fn new(raw: impl Into<String>) -> Result<Self, HttpsUrlError> {
        let raw = raw.into();
        let (authority_start, https) = if let Some(rest) = raw.strip_prefix("https://") {
            if rest.is_empty() {
                return Err(HttpsUrlError::EmptyAuthority);
            }
            (8, true)
        } else if let Some(rest) = raw.strip_prefix("http://") {
            if rest.is_empty() {
                return Err(HttpsUrlError::EmptyAuthority);
            }
            (7, false)
        } else {
            return Err(HttpsUrlError::MissingScheme);
        };
        if let Some(pos) = raw.find('\0') {
            return Err(HttpsUrlError::NulByte { offset: pos });
        }
        Ok(Self {
            raw,
            authority_start,
            https,
        })
    }

    /// Borrow the underlying URL string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The substring after the scheme (everything past `://`).
    #[must_use]
    pub fn authority_and_path(&self) -> &str {
        &self.raw[self.authority_start..]
    }

    /// `true` when the scheme is `https://`.
    #[must_use]
    pub const fn is_https(&self) -> bool {
        self.https
    }
}

impl AsRef<str> for HttpsUrl {
    fn as_ref(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for HttpsUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Why an [`HttpsUrl`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HttpsUrlError {
    /// The input does not begin with `http://` or `https://`.
    #[error("URL must begin with `http://` or `https://`")]
    MissingScheme,
    /// The scheme is present but the authority is empty.
    #[error("URL has no authority after the scheme")]
    EmptyAuthority,
    /// The URL contains a NUL byte.
    #[error("URL cannot contain a NUL byte")]
    NulByte {
        /// Byte offset of the NUL.
        offset: usize,
    },
}

impl ValidationError for HttpsUrlError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::MissingScheme => Some(0),
            Self::EmptyAuthority => None,
            Self::NulByte { offset } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("only `http://` and `https://` are recognised — local files use a plain path")
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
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
}
