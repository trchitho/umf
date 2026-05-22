//! Host / locale / timezone newtypes.
//!
//! These validate the lexical shape of `HOSTNAME`, `LOCALE`, and `TIMEZONE`
//! arguments. None of them touches the filesystem — the builder still
//! verifies a timezone exists under `/usr/share/zoneinfo/` at runtime, and
//! the host kernel ultimately decides whether a locale is supported.

use std::fmt;

use thiserror::Error;

use super::ValidationError;

// ════════════════════════════════════════════════════════════════════════════
// HostnameValue — RFC 1123 hostname
// ════════════════════════════════════════════════════════════════════════════

/// A hostname per RFC 1123.
///
/// Grammar:
/// - Total length ≤ 253.
/// - One or more `.`-separated labels.
/// - Each label is 1–63 characters from `[A-Za-z0-9-]`.
/// - A label cannot start or end with `-`.
/// - The final label is not purely numeric (to avoid IPv4-address shapes).
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostnameValue(String);

impl HostnameValue {
    /// Maximum hostname length per RFC 1035 / 1123.
    pub const MAX_LEN: usize = 253;
    /// Maximum length of a single label.
    pub const MAX_LABEL_LEN: usize = 63;

    /// Parse and validate a hostname.
    ///
    /// # Errors
    /// Returns a [`HostnameError`] when the input violates the RFC 1123
    /// grammar.
    pub fn new(raw: impl Into<String>) -> Result<Self, HostnameError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(HostnameError::Empty);
        }
        if raw.len() > Self::MAX_LEN {
            return Err(HostnameError::TooLong { len: raw.len() });
        }
        let mut label_start = 0usize;
        let bytes = raw.as_bytes();
        let mut last_label_start = 0usize;
        let mut last_label_end = 0usize;
        let mut i = 0usize;
        while i <= bytes.len() {
            if i == bytes.len() || bytes[i] == b'.' {
                let label = &raw[label_start..i];
                if label.is_empty() {
                    return Err(HostnameError::EmptyLabel {
                        offset: label_start,
                    });
                }
                if label.len() > Self::MAX_LABEL_LEN {
                    return Err(HostnameError::LabelTooLong {
                        offset: label_start,
                        len: label.len(),
                    });
                }
                let first = label.as_bytes()[0];
                let last = label.as_bytes()[label.len() - 1];
                if first == b'-' {
                    return Err(HostnameError::LabelLeadingDash {
                        offset: label_start,
                    });
                }
                if last == b'-' {
                    return Err(HostnameError::LabelTrailingDash {
                        offset: label_start + label.len() - 1,
                    });
                }
                for (j, ch) in label.char_indices() {
                    if !(ch.is_ascii_alphanumeric() || ch == '-') {
                        return Err(HostnameError::BadChar {
                            ch,
                            offset: label_start + j,
                        });
                    }
                }
                last_label_start = label_start;
                last_label_end = i;
                label_start = i + 1;
            }
            i += 1;
        }
        // The last label cannot be purely numeric (per RFC 1123 §2.1 — the
        // top-level domain must contain at least one alphabetic character).
        let last_label = &raw[last_label_start..last_label_end];
        if last_label.chars().all(|c| c.is_ascii_digit()) {
            return Err(HostnameError::NumericTopLabel {
                offset: last_label_start,
            });
        }
        Ok(Self(raw))
    }

    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for HostnameValue {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HostnameValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`HostnameValue`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum HostnameError {
    /// The input is empty.
    #[error("hostname cannot be empty")]
    Empty,
    /// The total length exceeds 253 chars.
    #[error("hostname is {len} chars — RFC 1123 limit is 253")]
    TooLong {
        /// Actual length.
        len: usize,
    },
    /// A `.`-separated label is empty (e.g. `foo..bar` or `.foo`).
    #[error("hostname label cannot be empty")]
    EmptyLabel {
        /// Byte offset of the empty label.
        offset: usize,
    },
    /// A label exceeds 63 chars.
    #[error("hostname label is {len} chars — RFC 1123 limit is 63")]
    LabelTooLong {
        /// Byte offset of the over-long label.
        offset: usize,
        /// Actual length.
        len: usize,
    },
    /// A label starts with `-`.
    #[error("hostname label cannot start with `-`")]
    LabelLeadingDash {
        /// Byte offset of the leading dash.
        offset: usize,
    },
    /// A label ends with `-`.
    #[error("hostname label cannot end with `-`")]
    LabelTrailingDash {
        /// Byte offset of the trailing dash.
        offset: usize,
    },
    /// A label contains a character outside `[A-Za-z0-9-]`.
    #[error("hostname label may only contain letters, digits, and `-` — found `{ch}`")]
    BadChar {
        /// Offending character.
        ch: char,
        /// Byte offset.
        offset: usize,
    },
    /// The last label is purely numeric (looks like an IPv4 address).
    #[error("the top-level label of a hostname must contain a letter")]
    NumericTopLabel {
        /// Byte offset of the start of the numeric label.
        offset: usize,
    },
}

impl ValidationError for HostnameError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty | Self::TooLong { .. } => None,
            Self::EmptyLabel { offset }
            | Self::LabelTooLong { offset, .. }
            | Self::LabelLeadingDash { offset }
            | Self::LabelTrailingDash { offset }
            | Self::BadChar { offset, .. }
            | Self::NumericTopLabel { offset } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("hostnames look like `webserver`, `vm-01`, or `node1.cluster.example.com`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// LocaleValue — POSIX locale
// ════════════════════════════════════════════════════════════════════════════

/// A POSIX locale identifier.
///
/// Grammar (per the POSIX `LANG`/`LC_*` convention):
/// - `C` or `POSIX` — the canonical locale-free locales.
/// - `<language>[_<TERRITORY>][.<codeset>][@<modifier>]` otherwise.
///   - `<language>`: 2+ lowercase ASCII letters.
///   - `<TERRITORY>`: 2+ uppercase ASCII letters.
///   - `<codeset>`: alphanumeric + `-`.
///   - `<modifier>`: alphanumeric.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LocaleValue(String);

impl LocaleValue {
    /// Parse and validate a locale.
    ///
    /// # Errors
    /// Returns a [`LocaleError`] when the input violates the POSIX grammar.
    pub fn new(raw: impl Into<String>) -> Result<Self, LocaleError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(LocaleError::Empty);
        }
        if raw == "C" || raw == "POSIX" {
            return Ok(Self(raw));
        }
        // Split off optional `@<modifier>`.
        let (without_mod, modifier) = match raw.split_once('@') {
            Some((head, tail)) => (head, Some((tail, raw.find('@').unwrap_or(0) + 1))),
            None => (raw.as_str(), None),
        };
        // Split off optional `.<codeset>`.
        let (without_codeset, codeset) = match without_mod.split_once('.') {
            Some((head, tail)) => (head, Some((tail, head.len() + 1))),
            None => (without_mod, None),
        };
        // Split off optional `_<TERRITORY>`.
        let (language, territory) = match without_codeset.split_once('_') {
            Some((head, tail)) => (head, Some((tail, head.len() + 1))),
            None => (without_codeset, None),
        };
        if language.is_empty() {
            return Err(LocaleError::EmptyLanguage);
        }
        if language.len() < 2 || !language.chars().all(|c| c.is_ascii_lowercase()) {
            return Err(LocaleError::BadLanguage {
                offset: 0,
                got: language.to_string(),
            });
        }
        if let Some((terr, off)) = territory {
            if terr.is_empty() {
                return Err(LocaleError::EmptyTerritory { offset: off });
            }
            if terr.len() < 2 || !terr.chars().all(|c| c.is_ascii_uppercase()) {
                return Err(LocaleError::BadTerritory {
                    offset: off,
                    got: terr.to_string(),
                });
            }
        }
        if let Some((cs, off)) = codeset {
            if cs.is_empty() {
                return Err(LocaleError::EmptyCodeset { offset: off });
            }
            if !cs.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Err(LocaleError::BadCodeset {
                    offset: off,
                    got: cs.to_string(),
                });
            }
        }
        if let Some((m, off)) = modifier {
            if m.is_empty() {
                return Err(LocaleError::EmptyModifier { offset: off });
            }
            if !m.chars().all(|c| c.is_ascii_alphanumeric()) {
                return Err(LocaleError::BadModifier {
                    offset: off,
                    got: m.to_string(),
                });
            }
        }
        Ok(Self(raw))
    }

    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for LocaleValue {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LocaleValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`LocaleValue`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LocaleError {
    /// The input is empty.
    #[error("locale cannot be empty")]
    Empty,
    /// The language part (before `_`/`.`/`@`) is empty.
    #[error("locale language part is empty")]
    EmptyLanguage,
    /// The language part is not 2+ lowercase letters.
    #[error("locale language `{got}` must be 2+ lowercase letters")]
    BadLanguage {
        /// Byte offset (always 0).
        offset: usize,
        /// The string we tried to parse.
        got: String,
    },
    /// The territory part (after `_`) is empty.
    #[error("locale territory part is empty")]
    EmptyTerritory {
        /// Byte offset of the (empty) territory.
        offset: usize,
    },
    /// The territory part is not 2+ uppercase letters.
    #[error("locale territory `{got}` must be 2+ uppercase letters")]
    BadTerritory {
        /// Byte offset of the start of the territory.
        offset: usize,
        /// The string we tried to parse.
        got: String,
    },
    /// The codeset part (after `.`) is empty.
    #[error("locale codeset part is empty")]
    EmptyCodeset {
        /// Byte offset of the (empty) codeset.
        offset: usize,
    },
    /// The codeset part contains disallowed characters.
    #[error("locale codeset `{got}` may only contain letters, digits, and `-`")]
    BadCodeset {
        /// Byte offset of the start of the codeset.
        offset: usize,
        /// The string we tried to parse.
        got: String,
    },
    /// The modifier part (after `@`) is empty.
    #[error("locale modifier part is empty")]
    EmptyModifier {
        /// Byte offset of the (empty) modifier.
        offset: usize,
    },
    /// The modifier part contains disallowed characters.
    #[error("locale modifier `{got}` may only contain letters and digits")]
    BadModifier {
        /// Byte offset of the start of the modifier.
        offset: usize,
        /// The string we tried to parse.
        got: String,
    },
}

impl ValidationError for LocaleError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty | Self::EmptyLanguage => None,
            Self::BadLanguage { offset, .. }
            | Self::EmptyTerritory { offset }
            | Self::BadTerritory { offset, .. }
            | Self::EmptyCodeset { offset }
            | Self::BadCodeset { offset, .. }
            | Self::EmptyModifier { offset }
            | Self::BadModifier { offset, .. } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("examples: `C`, `en_US.UTF-8`, `de_DE@euro`, `fr_FR.UTF-8@euro`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// IanaTimezone — IANA timezone identifier (syntactic only)
// ════════════════════════════════════════════════════════════════════════════

/// An IANA timezone identifier.
///
/// Grammar (syntactic — we don't ship the IANA tz database):
/// - One or more `/`-separated components.
/// - Each component starts with an ASCII letter.
/// - Subsequent characters are letters, digits, `_`, `-`, `+`.
/// - Allows leaf-only forms like `UTC`, `GMT`, plus the canonical
///   `<Region>/<City>` shapes (`Europe/Paris`, `America/Argentina/Cordoba`).
///
/// The builder validates against `/usr/share/zoneinfo/` at runtime; this
/// type guarantees only that the value is *shaped* like a tz identifier.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct IanaTimezone(String);

impl IanaTimezone {
    /// Parse and validate a timezone identifier.
    ///
    /// # Errors
    /// Returns an [`IanaTimezoneError`] when the input violates the
    /// syntactic grammar.
    pub fn new(raw: impl Into<String>) -> Result<Self, IanaTimezoneError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(IanaTimezoneError::Empty);
        }
        let mut start = 0usize;
        let bytes = raw.as_bytes();
        let mut i = 0usize;
        while i <= bytes.len() {
            if i == bytes.len() || bytes[i] == b'/' {
                let component = &raw[start..i];
                if component.is_empty() {
                    return Err(IanaTimezoneError::EmptyComponent { offset: start });
                }
                let first = component.as_bytes()[0];
                if !first.is_ascii_alphabetic() {
                    return Err(IanaTimezoneError::ComponentBadLeadingChar {
                        ch: first as char,
                        offset: start,
                    });
                }
                for (j, ch) in component.char_indices().skip(1) {
                    if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '+')) {
                        return Err(IanaTimezoneError::ComponentBadChar {
                            ch,
                            offset: start + j,
                        });
                    }
                }
                start = i + 1;
            }
            i += 1;
        }
        Ok(Self(raw))
    }

    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for IanaTimezone {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for IanaTimezone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why an [`IanaTimezone`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum IanaTimezoneError {
    /// The input is empty.
    #[error("timezone cannot be empty")]
    Empty,
    /// A `/`-separated component is empty.
    #[error("timezone has an empty component")]
    EmptyComponent {
        /// Byte offset of the empty component.
        offset: usize,
    },
    /// A component starts with a non-letter character.
    #[error("timezone component must start with a letter, found `{ch}`")]
    ComponentBadLeadingChar {
        /// Offending character.
        ch: char,
        /// Byte offset.
        offset: usize,
    },
    /// A component contains a character outside `[A-Za-z0-9_+-]`.
    #[error("timezone component contains invalid character `{ch}`")]
    ComponentBadChar {
        /// Offending character.
        ch: char,
        /// Byte offset.
        offset: usize,
    },
}

impl ValidationError for IanaTimezoneError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::EmptyComponent { offset }
            | Self::ComponentBadLeadingChar { offset, .. }
            | Self::ComponentBadChar { offset, .. } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("examples: `UTC`, `Europe/Paris`, `America/Argentina/Cordoba`, `Etc/GMT+1`")
    }
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    // ── HostnameValue ───────────────────────────────────────────────────────

    #[test]
    fn hostname_accepts_single_label() {
        HostnameValue::new("webserver").unwrap();
        HostnameValue::new("vm-01").unwrap();
    }

    #[test]
    fn hostname_accepts_fqdn() {
        HostnameValue::new("node1.cluster.example.com").unwrap();
    }

    #[test]
    fn hostname_rejects_empty() {
        assert!(matches!(HostnameValue::new(""), Err(HostnameError::Empty)));
    }

    #[test]
    fn hostname_rejects_leading_dash() {
        let err = HostnameValue::new("-bad").unwrap_err();
        assert!(matches!(err, HostnameError::LabelLeadingDash { offset: 0 }));
    }

    #[test]
    fn hostname_rejects_trailing_dash() {
        let err = HostnameValue::new("bad-").unwrap_err();
        assert!(matches!(
            err,
            HostnameError::LabelTrailingDash { offset: 3 }
        ));
    }

    #[test]
    fn hostname_rejects_double_dot() {
        let err = HostnameValue::new("foo..bar").unwrap_err();
        assert!(matches!(err, HostnameError::EmptyLabel { offset: 4 }));
    }

    #[test]
    fn hostname_rejects_invalid_char() {
        let err = HostnameValue::new("foo.bar_baz").unwrap_err();
        assert!(matches!(err, HostnameError::BadChar { ch: '_', offset: 7 }));
    }

    #[test]
    fn hostname_rejects_label_too_long() {
        let long = "a".repeat(64);
        let err = HostnameValue::new(long).unwrap_err();
        assert!(matches!(err, HostnameError::LabelTooLong { len: 64, .. }));
    }

    #[test]
    fn hostname_rejects_numeric_top_label() {
        let err = HostnameValue::new("foo.123").unwrap_err();
        assert!(matches!(err, HostnameError::NumericTopLabel { offset: 4 }));
    }

    // ── LocaleValue ─────────────────────────────────────────────────────────

    #[test]
    fn locale_accepts_c_and_posix() {
        LocaleValue::new("C").unwrap();
        LocaleValue::new("POSIX").unwrap();
    }

    #[test]
    fn locale_accepts_language_only() {
        LocaleValue::new("en").unwrap();
        LocaleValue::new("fr").unwrap();
    }

    #[test]
    fn locale_accepts_language_territory() {
        LocaleValue::new("en_US").unwrap();
        LocaleValue::new("de_DE").unwrap();
    }

    #[test]
    fn locale_accepts_full() {
        LocaleValue::new("en_US.UTF-8").unwrap();
        LocaleValue::new("de_DE.UTF-8@euro").unwrap();
        LocaleValue::new("fr_FR@euro").unwrap();
    }

    #[test]
    fn locale_rejects_empty() {
        assert!(matches!(LocaleValue::new(""), Err(LocaleError::Empty)));
    }

    #[test]
    fn locale_rejects_uppercase_language() {
        let err = LocaleValue::new("EN_US").unwrap_err();
        assert!(matches!(err, LocaleError::BadLanguage { .. }));
    }

    #[test]
    fn locale_rejects_lowercase_territory() {
        let err = LocaleValue::new("en_us").unwrap_err();
        assert!(matches!(err, LocaleError::BadTerritory { .. }));
    }

    #[test]
    fn locale_rejects_empty_codeset() {
        let err = LocaleValue::new("en_US.").unwrap_err();
        assert!(matches!(err, LocaleError::EmptyCodeset { .. }));
    }

    #[test]
    fn locale_rejects_empty_modifier() {
        let err = LocaleValue::new("en_US@").unwrap_err();
        assert!(matches!(err, LocaleError::EmptyModifier { .. }));
    }

    // ── IanaTimezone ────────────────────────────────────────────────────────

    #[test]
    fn timezone_accepts_utc_and_gmt() {
        IanaTimezone::new("UTC").unwrap();
        IanaTimezone::new("GMT").unwrap();
    }

    #[test]
    fn timezone_accepts_region_city() {
        IanaTimezone::new("Europe/Paris").unwrap();
        IanaTimezone::new("America/New_York").unwrap();
        IanaTimezone::new("America/Argentina/Cordoba").unwrap();
    }

    #[test]
    fn timezone_accepts_etc_offset() {
        IanaTimezone::new("Etc/GMT+1").unwrap();
        IanaTimezone::new("Etc/UTC").unwrap();
    }

    #[test]
    fn timezone_rejects_empty() {
        assert!(matches!(
            IanaTimezone::new(""),
            Err(IanaTimezoneError::Empty)
        ));
    }

    #[test]
    fn timezone_rejects_leading_digit() {
        let err = IanaTimezone::new("1zone").unwrap_err();
        assert!(matches!(
            err,
            IanaTimezoneError::ComponentBadLeadingChar { ch: '1', offset: 0 }
        ));
    }

    #[test]
    fn timezone_rejects_double_slash() {
        let err = IanaTimezone::new("Europe//Paris").unwrap_err();
        assert!(matches!(
            err,
            IanaTimezoneError::EmptyComponent { offset: 7 }
        ));
    }

    #[test]
    fn timezone_rejects_invalid_char() {
        let err = IanaTimezone::new("Europe/Paris!").unwrap_err();
        assert!(matches!(
            err,
            IanaTimezoneError::ComponentBadChar { ch: '!', .. }
        ));
    }
}
