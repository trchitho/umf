//! Identifier-class newtypes — label keys, env/arg names, stage names,
//! secret ids, service unit names, usernames.
//!
//! Each type validates only the syntax of its argument and stores the value
//! as a private `String` so consumers (parser tests, builder, render) keep
//! working through [`AsRef<str>`], [`Display`](std::fmt::Display), and the
//! `as_str` accessor.

use std::fmt;

use thiserror::Error;

use super::ValidationError;

// ════════════════════════════════════════════════════════════════════════════
// LabelKey — OCI label key (reverse-DNS, lowercase alnum + `.` + `-`)
// ════════════════════════════════════════════════════════════════════════════

/// An OCI label key.
///
/// Grammar (per the OCI image spec annotation key conventions): reverse-DNS;
/// lowercase ASCII alphanumeric + `.` + `-`; each `.`-separated segment
/// non-empty and starts with a letter; no consecutive separators; no leading
/// or trailing separator.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LabelKey(String);

impl LabelKey {
    /// Parse and validate a label key.
    ///
    /// # Errors
    /// Returns a [`LabelKeyError`] when the input violates the OCI label key
    /// grammar.
    pub fn new(raw: impl Into<String>) -> Result<Self, LabelKeyError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(LabelKeyError::Empty);
        }
        let bytes = raw.as_bytes();
        // First char of the whole key must start a segment — letter.
        if !bytes[0].is_ascii_lowercase() {
            return Err(LabelKeyError::InvalidSegmentStart {
                ch: raw.chars().next().unwrap_or('?'),
                offset: 0,
            });
        }
        let mut prev_was_separator = false;
        for (i, ch) in raw.char_indices() {
            match ch {
                'a'..='z' | '0'..='9' => prev_was_separator = false,
                '.' | '-' => {
                    if prev_was_separator {
                        return Err(LabelKeyError::ConsecutiveSeparators { offset: i });
                    }
                    if i == 0 {
                        return Err(LabelKeyError::LeadingSeparator { ch, offset: 0 });
                    }
                    prev_was_separator = true;
                }
                _ => return Err(LabelKeyError::InvalidChar { ch, offset: i }),
            }
        }
        if prev_was_separator {
            return Err(LabelKeyError::TrailingSeparator {
                offset: raw.len().saturating_sub(1),
            });
        }
        // Reverse-DNS shape: each `.`-segment must start with a letter.
        let mut segment_start = 0;
        for (i, ch) in raw.char_indices() {
            if ch == '.' {
                let segment = &raw[segment_start..i];
                if let Some(first) = segment.chars().next()
                    && !first.is_ascii_lowercase()
                {
                    return Err(LabelKeyError::InvalidSegmentStart {
                        ch: first,
                        offset: segment_start,
                    });
                }
                segment_start = i + 1;
            }
        }
        let last_segment = &raw[segment_start..];
        if let Some(first) = last_segment.chars().next()
            && !first.is_ascii_lowercase()
        {
            return Err(LabelKeyError::InvalidSegmentStart {
                ch: first,
                offset: segment_start,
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

impl AsRef<str> for LabelKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LabelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`LabelKey`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LabelKeyError {
    /// The input string is empty.
    #[error("label key cannot be empty")]
    Empty,
    /// A `.`-separated segment starts with something other than a lowercase letter.
    #[error("label key segment must start with a lowercase letter, not `{ch}`")]
    InvalidSegmentStart {
        /// The offending character.
        ch: char,
        /// Byte offset where the segment starts.
        offset: usize,
    },
    /// A character outside `[a-z0-9.-]` appeared.
    #[error("label key may only contain lowercase letters, digits, `.`, and `-` — found `{ch}`")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        offset: usize,
    },
    /// `.` or `-` appeared at the start.
    #[error("label key cannot start with `{ch}`")]
    LeadingSeparator {
        /// The leading separator character.
        ch: char,
        /// Always 0; kept for uniform mapping into the parser sub-span helper.
        offset: usize,
    },
    /// `.` or `-` appeared at the end.
    #[error("label key cannot end with a separator")]
    TrailingSeparator {
        /// Byte offset of the trailing separator.
        offset: usize,
    },
    /// Two separators (`.` or `-`) appeared back-to-back.
    #[error("label key cannot contain consecutive separators")]
    ConsecutiveSeparators {
        /// Byte offset of the second separator.
        offset: usize,
    },
}

impl ValidationError for LabelKeyError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::InvalidSegmentStart { offset, .. }
            | Self::InvalidChar { offset, .. }
            | Self::LeadingSeparator { offset, .. }
            | Self::TrailingSeparator { offset }
            | Self::ConsecutiveSeparators { offset } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("OCI label keys are reverse-DNS, e.g. `org.imagilux.umf.author`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// LabelValue — UTF-8, no NUL byte
// ════════════════════════════════════════════════════════════════════════════

/// An OCI label value.
///
/// Labels are otherwise opaque per the OCI image spec; we only forbid embedded
/// NUL bytes, which would break the downstream Dockerfile / OCI manifest
/// emission.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct LabelValue(String);

impl LabelValue {
    /// Validate a label value.
    ///
    /// # Errors
    /// Returns a [`LabelValueError`] when the input contains a NUL byte.
    pub fn new(raw: impl Into<String>) -> Result<Self, LabelValueError> {
        let raw = raw.into();
        if let Some(pos) = raw.find('\0') {
            return Err(LabelValueError::NulByte { offset: pos });
        }
        Ok(Self(raw))
    }

    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for LabelValue {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LabelValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`LabelValue`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LabelValueError {
    /// The value contains a NUL byte.
    #[error("label value cannot contain a NUL byte")]
    NulByte {
        /// Byte offset of the NUL.
        offset: usize,
    },
}

impl ValidationError for LabelValueError {
    fn offset(&self) -> Option<usize> {
        let Self::NulByte { offset } = self;
        Some(*offset)
    }
}

// ════════════════════════════════════════════════════════════════════════════
// EnvVarName — POSIX env var name (`[A-Za-z_][A-Za-z0-9_]*`)
// ════════════════════════════════════════════════════════════════════════════

/// A POSIX environment variable name.
///
/// Grammar: `[A-Za-z_][A-Za-z0-9_]*` — the rule used by every POSIX shell.
/// Also used for `ARG` names, which carry the same constraints.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvVarName(String);

impl EnvVarName {
    /// Parse and validate an env var name.
    ///
    /// # Errors
    /// Returns an [`EnvVarNameError`] when the input is empty, starts with a
    /// digit, or contains a character outside `[A-Za-z0-9_]`.
    pub fn new(raw: impl Into<String>) -> Result<Self, EnvVarNameError> {
        let raw = raw.into();
        let mut chars = raw.char_indices();
        let Some((_, first)) = chars.next() else {
            return Err(EnvVarNameError::Empty);
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(EnvVarNameError::InvalidLeadingChar { ch: first });
        }
        for (i, ch) in chars {
            if !(ch.is_ascii_alphanumeric() || ch == '_') {
                return Err(EnvVarNameError::InvalidChar { ch, offset: i });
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

impl AsRef<str> for EnvVarName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EnvVarName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why an [`EnvVarName`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnvVarNameError {
    /// The input is empty.
    #[error("environment variable name cannot be empty")]
    Empty,
    /// The first character is not a letter or `_`.
    #[error("environment variable name must start with a letter or `_`, not `{ch}`")]
    InvalidLeadingChar {
        /// The offending leading character.
        ch: char,
    },
    /// A subsequent character is not `[A-Za-z0-9_]`.
    #[error("environment variable name may only contain letters, digits, and `_` — found `{ch}`")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        offset: usize,
    },
}

impl ValidationError for EnvVarNameError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::InvalidLeadingChar { .. } => Some(0),
            Self::InvalidChar { offset, .. } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("env var names follow POSIX: `[A-Za-z_][A-Za-z0-9_]*`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// EnvVarValue — UTF-8, no NUL byte
// ════════════════════════════════════════════════════════════════════════════

/// An environment variable value (or ARG default).
///
/// We only forbid embedded NUL bytes, which the kernel uses as the argv
/// separator and which break OCI manifest serialization.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvVarValue(String);

impl EnvVarValue {
    /// Validate an env var value.
    ///
    /// # Errors
    /// Returns an [`EnvVarValueError`] when the input contains a NUL byte.
    pub fn new(raw: impl Into<String>) -> Result<Self, EnvVarValueError> {
        let raw = raw.into();
        if let Some(pos) = raw.find('\0') {
            return Err(EnvVarValueError::NulByte { offset: pos });
        }
        Ok(Self(raw))
    }

    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl AsRef<str> for EnvVarValue {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EnvVarValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why an [`EnvVarValue`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum EnvVarValueError {
    /// The value contains a NUL byte.
    #[error("environment variable value cannot contain a NUL byte")]
    NulByte {
        /// Byte offset of the NUL.
        offset: usize,
    },
}

impl ValidationError for EnvVarValueError {
    fn offset(&self) -> Option<usize> {
        let Self::NulByte { offset } = self;
        Some(*offset)
    }
}

// ════════════════════════════════════════════════════════════════════════════
// StageName — bare identifier (`[A-Za-z_][A-Za-z0-9_-]*`)
// ════════════════════════════════════════════════════════════════════════════

/// A multi-stage stage name (`FROM ... AS <name>` and `ADD --from=<name>`).
///
/// Grammar: `[A-Za-z_][A-Za-z0-9_-]*` — bare identifier shape, dash allowed
/// after the first character. Matches the Docker convention for stage names.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StageName(String);

impl StageName {
    /// Parse and validate a stage name.
    ///
    /// # Errors
    /// Returns a [`StageNameError`] when the input is empty, starts with a
    /// digit or dash, or contains an invalid character.
    pub fn new(raw: impl Into<String>) -> Result<Self, StageNameError> {
        let raw = raw.into();
        let mut chars = raw.char_indices();
        let Some((_, first)) = chars.next() else {
            return Err(StageNameError::Empty);
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(StageNameError::InvalidLeadingChar { ch: first });
        }
        for (i, ch) in chars {
            if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
                return Err(StageNameError::InvalidChar { ch, offset: i });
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

impl AsRef<str> for StageName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for StageName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`StageName`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StageNameError {
    /// The input is empty.
    #[error("stage name cannot be empty")]
    Empty,
    /// The first character is not a letter or `_`.
    #[error("stage name must start with a letter or `_`, not `{ch}`")]
    InvalidLeadingChar {
        /// The offending leading character.
        ch: char,
    },
    /// A subsequent character is outside `[A-Za-z0-9_-]`.
    #[error("stage name may only contain letters, digits, `_`, and `-` — found `{ch}`")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        offset: usize,
    },
}

impl ValidationError for StageNameError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::InvalidLeadingChar { .. } => Some(0),
            Self::InvalidChar { offset, .. } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("stage names look like identifiers: e.g. `builder`, `runtime-stage`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// SecretId — `[A-Za-z_][A-Za-z0-9_-]*`
// ════════════════════════════════════════════════════════════════════════════

/// A build secret id (`RUN --mount=type=secret,id=<id>`).
///
/// Same grammar as a stage name — bare identifier with `-` allowed after the
/// first character. Matches the BuildKit convention.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SecretId(String);

impl SecretId {
    /// Parse and validate a secret id.
    ///
    /// # Errors
    /// Returns a [`SecretIdError`] when the input is empty, starts with a
    /// digit or dash, or contains an invalid character.
    pub fn new(raw: impl Into<String>) -> Result<Self, SecretIdError> {
        let raw = raw.into();
        let mut chars = raw.char_indices();
        let Some((_, first)) = chars.next() else {
            return Err(SecretIdError::Empty);
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return Err(SecretIdError::InvalidLeadingChar { ch: first });
        }
        for (i, ch) in chars {
            if !(ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
                return Err(SecretIdError::InvalidChar { ch, offset: i });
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

impl AsRef<str> for SecretId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SecretId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`SecretId`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SecretIdError {
    /// The input is empty.
    #[error("secret id cannot be empty")]
    Empty,
    /// The first character is not a letter or `_`.
    #[error("secret id must start with a letter or `_`, not `{ch}`")]
    InvalidLeadingChar {
        /// The offending leading character.
        ch: char,
    },
    /// A subsequent character is outside `[A-Za-z0-9_-]`.
    #[error("secret id may only contain letters, digits, `_`, and `-` — found `{ch}`")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        offset: usize,
    },
}

impl ValidationError for SecretIdError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::InvalidLeadingChar { .. } => Some(0),
            Self::InvalidChar { offset, .. } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("secret ids look like identifiers: e.g. `signing-key`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// ServiceUnitName — systemd / OpenRC unit name with optional unit-type suffix
// ════════════════════════════════════════════════════════════════════════════

/// Known systemd unit-type suffixes (per `man systemd.unit`).
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnitSuffix {
    /// `.service`
    Service,
    /// `.socket`
    Socket,
    /// `.timer`
    Timer,
    /// `.target`
    Target,
    /// `.path`
    Path,
    /// `.mount`
    Mount,
    /// `.device`
    Device,
    /// `.swap`
    Swap,
    /// `.slice`
    Slice,
    /// `.scope`
    Scope,
    /// `.automount`
    Automount,
}

impl UnitSuffix {
    /// String form of the suffix, without the leading `.`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Service => "service",
            Self::Socket => "socket",
            Self::Timer => "timer",
            Self::Target => "target",
            Self::Path => "path",
            Self::Mount => "mount",
            Self::Device => "device",
            Self::Swap => "swap",
            Self::Slice => "slice",
            Self::Scope => "scope",
            Self::Automount => "automount",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        Some(match s {
            "service" => Self::Service,
            "socket" => Self::Socket,
            "timer" => Self::Timer,
            "target" => Self::Target,
            "path" => Self::Path,
            "mount" => Self::Mount,
            "device" => Self::Device,
            "swap" => Self::Swap,
            "slice" => Self::Slice,
            "scope" => Self::Scope,
            "automount" => Self::Automount,
            _ => return None,
        })
    }
}

impl fmt::Display for UnitSuffix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A systemd / OpenRC service unit name (`ENABLE <unit>`, `DISABLE <unit>`).
///
/// Grammar: characters in the set `[A-Za-z0-9_:.@-]+`, non-empty. When the
/// name ends with `.<known-suffix>` (one of [`UnitSuffix`]'s variants) the
/// suffix is parsed out and accessible via [`ServiceUnitName::suffix`]; the
/// part before the final `.` is the bare name available via
/// [`ServiceUnitName::bare_name`].
///
/// The builder uses these accessors to emit per-init-system file paths
/// without re-parsing the string at runtime: systemd writes
/// `<bare>.service` when there's no explicit suffix; OpenRC strips any
/// suffix.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServiceUnitName {
    raw: String,
    /// Byte offset where the suffix starts (after the final `.`), if any.
    suffix_start: Option<usize>,
    suffix: Option<UnitSuffix>,
}

impl ServiceUnitName {
    /// Parse and validate a service unit name.
    ///
    /// # Errors
    /// Returns a [`ServiceUnitNameError`] when the input is empty, contains a
    /// disallowed character, or ends with an unknown unit-type suffix (i.e.
    /// something that looks like a suffix but isn't one of the supported
    /// systemd unit types).
    pub fn new(raw: impl Into<String>) -> Result<Self, ServiceUnitNameError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(ServiceUnitNameError::Empty);
        }
        for (i, ch) in raw.char_indices() {
            if !(ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-' | '@' | ':')) {
                return Err(ServiceUnitNameError::InvalidChar { ch, offset: i });
            }
        }
        // Suffix detection: split on the last `.`. If the right side matches
        // a known UnitSuffix, treat it as the suffix; if it looks like one
        // (alpha-only, non-empty) but isn't known, reject as an unknown
        // suffix to catch typos like `.serivce`.
        if let Some(dot_pos) = raw.rfind('.') {
            let tail = &raw[dot_pos + 1..];
            if !tail.is_empty() && tail.chars().all(|c| c.is_ascii_alphabetic()) {
                if let Some(suf) = UnitSuffix::from_str(tail) {
                    if dot_pos == 0 {
                        return Err(ServiceUnitNameError::EmptyBareName);
                    }
                    return Ok(Self {
                        raw,
                        suffix_start: Some(dot_pos + 1),
                        suffix: Some(suf),
                    });
                }
                return Err(ServiceUnitNameError::UnknownSuffix {
                    suffix: tail.to_string(),
                    offset: dot_pos + 1,
                });
            }
        }
        Ok(Self {
            raw,
            suffix_start: None,
            suffix: None,
        })
    }

    /// Full unit name including any suffix (`nginx.service`, `network`).
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The unit-type suffix, if one is explicitly present.
    #[must_use]
    pub const fn suffix(&self) -> Option<UnitSuffix> {
        self.suffix
    }

    /// The bare name (without any unit-type suffix).
    ///
    /// `ServiceUnitName::new("nginx.service")?.bare_name()` returns `"nginx"`;
    /// `ServiceUnitName::new("network")?.bare_name()` returns `"network"`.
    #[must_use]
    pub fn bare_name(&self) -> &str {
        match self.suffix_start {
            Some(pos) => &self.raw[..pos - 1],
            None => &self.raw,
        }
    }

    /// Return the unit name fully qualified with `default` if no suffix is set,
    /// otherwise the original name. Allocates only when adding a suffix.
    #[must_use]
    pub fn with_default_suffix(&self, default: UnitSuffix) -> String {
        if self.suffix.is_some() {
            self.raw.clone()
        } else {
            format!("{}.{}", self.raw, default.as_str())
        }
    }
}

impl AsRef<str> for ServiceUnitName {
    fn as_ref(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for ServiceUnitName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

/// Why a [`ServiceUnitName`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ServiceUnitNameError {
    /// The input is empty.
    #[error("service unit name cannot be empty")]
    Empty,
    /// `.<known-suffix>` with nothing before the dot (e.g. `.service`).
    #[error("service unit name has an empty base — needs a name before the `.<suffix>`")]
    EmptyBareName,
    /// A character outside the allowed alphabet appeared.
    #[error(
        "service unit name may only contain letters, digits, `_`, `.`, `-`, `@`, and `:` — found `{ch}`"
    )]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        offset: usize,
    },
    /// The trailing `.<word>` does not match any known systemd unit type.
    #[error(
        "unknown service unit suffix `.{suffix}` — expected one of `service`, `socket`, `timer`, `target`, `path`, `mount`, `device`, `swap`, `slice`, `scope`, `automount`"
    )]
    UnknownSuffix {
        /// The string after the trailing `.`.
        suffix: String,
        /// Byte offset where the suffix starts.
        offset: usize,
    },
}

impl ValidationError for ServiceUnitNameError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty | Self::EmptyBareName => None,
            Self::InvalidChar { offset, .. } | Self::UnknownSuffix { offset, .. } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("examples: `nginx`, `nginx.service`, `getty@tty1.service`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Username — POSIX login name (or numeric uid), with optional `:<group>`
// ════════════════════════════════════════════════════════════════════════════

/// A user spec for `USER <name>`.
///
/// Accepts a POSIX login name (`[a-z_][a-z0-9_-]*\\$?`, max 32 chars), a
/// numeric uid (`u32`), or a `user:group` pair using the same grammar for
/// each side. The newtype validates the syntax and stores the raw string;
/// consumers (the Dockerfile emitter) reuse the string verbatim.
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Username(String);

impl Username {
    /// Maximum length of a single login-name component, per POSIX `useradd`.
    pub const MAX_LOGIN_LEN: usize = 32;

    /// Parse and validate a user spec.
    ///
    /// # Errors
    /// Returns a [`UsernameError`] when the input is empty, has an empty
    /// user/group component around the `:`, exceeds the per-component length
    /// cap, or contains an invalid character.
    pub fn new(raw: impl Into<String>) -> Result<Self, UsernameError> {
        let raw = raw.into();
        if raw.is_empty() {
            return Err(UsernameError::Empty);
        }
        let (user, group_offset) = match raw.find(':') {
            Some(pos) => (&raw[..pos], Some(pos + 1)),
            None => (raw.as_str(), None),
        };
        if user.is_empty() {
            return Err(UsernameError::EmptyUser);
        }
        validate_user_component(user, 0)?;
        if let Some(off) = group_offset {
            let group = &raw[off..];
            if group.is_empty() {
                return Err(UsernameError::EmptyGroup { offset: off });
            }
            validate_user_component(group, off)?;
        }
        Ok(Self(raw))
    }

    /// Borrow the underlying string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn validate_user_component(component: &str, base_offset: usize) -> Result<(), UsernameError> {
    // Numeric uid/gid: must fit in u32.
    if component.chars().all(|c| c.is_ascii_digit()) {
        if component.parse::<u32>().is_err() {
            return Err(UsernameError::NumericOverflow {
                offset: base_offset,
            });
        }
        return Ok(());
    }
    if component.len() > Username::MAX_LOGIN_LEN {
        return Err(UsernameError::TooLong {
            offset: base_offset,
            len: component.len(),
        });
    }
    let mut chars = component.char_indices();
    // Safe to unwrap: caller guarantees `component` is non-empty.
    let Some((_, first)) = chars.next() else {
        return Err(UsernameError::Empty);
    };
    if !(first.is_ascii_lowercase() || first == '_') {
        return Err(UsernameError::InvalidLeadingChar {
            ch: first,
            offset: base_offset,
        });
    }
    let end_byte = component.len();
    let trailing_dollar = component.ends_with('$');
    let body_end = if trailing_dollar {
        end_byte - 1
    } else {
        end_byte
    };
    for (i, ch) in chars {
        if i >= body_end {
            break;
        }
        if !(ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-') {
            return Err(UsernameError::InvalidChar {
                ch,
                offset: base_offset + i,
            });
        }
    }
    Ok(())
}

impl AsRef<str> for Username {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Username {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Why a [`Username`] failed to parse.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum UsernameError {
    /// The whole input is empty.
    #[error("user spec cannot be empty")]
    Empty,
    /// The part before `:` is empty.
    #[error("user component cannot be empty")]
    EmptyUser,
    /// The part after `:` is empty.
    #[error("group component cannot be empty")]
    EmptyGroup {
        /// Byte offset of the start of the (empty) group component.
        offset: usize,
    },
    /// A login-name component exceeds [`Username::MAX_LOGIN_LEN`] (32 chars).
    #[error("login-name component is {len} chars — POSIX limit is 32")]
    TooLong {
        /// Byte offset of the start of the over-long component.
        offset: usize,
        /// Actual length in bytes.
        len: usize,
    },
    /// A login-name component starts with something other than a lowercase
    /// letter or `_`.
    #[error("login name must start with a lowercase letter or `_`, not `{ch}`")]
    InvalidLeadingChar {
        /// The offending leading character.
        ch: char,
        /// Byte offset of the character (start of the component).
        offset: usize,
    },
    /// A login-name component contains a disallowed character.
    #[error("login name may only contain lowercase letters, digits, `_`, and `-` — found `{ch}`")]
    InvalidChar {
        /// The offending character.
        ch: char,
        /// Byte offset of the character.
        offset: usize,
    },
    /// A numeric uid/gid component does not fit in `u32`.
    #[error("numeric uid/gid must fit in 32 bits")]
    NumericOverflow {
        /// Byte offset where the numeric component starts.
        offset: usize,
    },
}

impl ValidationError for UsernameError {
    fn offset(&self) -> Option<usize> {
        match self {
            Self::Empty | Self::EmptyUser => None,
            Self::EmptyGroup { offset }
            | Self::TooLong { offset, .. }
            | Self::InvalidLeadingChar { offset, .. }
            | Self::InvalidChar { offset, .. }
            | Self::NumericOverflow { offset } => Some(*offset),
        }
    }

    fn hint(&self) -> Option<&'static str> {
        Some("examples: `nginx`, `1000`, `nginx:nginx`, `0:0`")
    }
}

// ════════════════════════════════════════════════════════════════════════════
// Tests
// ════════════════════════════════════════════════════════════════════════════

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    // ── LabelKey ────────────────────────────────────────────────────────────

    #[test]
    fn label_key_accepts_reverse_dns() {
        let k = LabelKey::new("org.imagilux.umf.author").unwrap();
        assert_eq!(k.as_str(), "org.imagilux.umf.author");
        assert_eq!(k.to_string(), "org.imagilux.umf.author");
    }

    #[test]
    fn label_key_accepts_single_segment() {
        LabelKey::new("name").unwrap();
        LabelKey::new("name-with-dashes").unwrap();
    }

    #[test]
    fn label_key_rejects_empty() {
        assert!(matches!(LabelKey::new(""), Err(LabelKeyError::Empty)));
    }

    #[test]
    fn label_key_rejects_leading_digit() {
        let err = LabelKey::new("2bad").unwrap_err();
        assert!(matches!(
            err,
            LabelKeyError::InvalidSegmentStart { ch: '2', offset: 0 }
        ));
        assert_eq!(err.offset(), Some(0));
    }

    #[test]
    fn label_key_rejects_uppercase() {
        let err = LabelKey::new("Org.bad").unwrap_err();
        assert!(matches!(err, LabelKeyError::InvalidSegmentStart { .. }));
    }

    #[test]
    fn label_key_rejects_trailing_dot() {
        let err = LabelKey::new("foo.").unwrap_err();
        assert!(matches!(
            err,
            LabelKeyError::TrailingSeparator { offset: 3 }
        ));
    }

    #[test]
    fn label_key_rejects_double_dot() {
        let err = LabelKey::new("foo..bar").unwrap_err();
        assert!(matches!(
            err,
            LabelKeyError::ConsecutiveSeparators { offset: 4 }
        ));
    }

    #[test]
    fn label_key_rejects_segment_starting_with_digit() {
        let err = LabelKey::new("foo.2bar").unwrap_err();
        assert!(matches!(
            err,
            LabelKeyError::InvalidSegmentStart { ch: '2', offset: 4 }
        ));
    }

    #[test]
    fn label_key_rejects_underscore() {
        let err = LabelKey::new("foo_bar").unwrap_err();
        assert!(matches!(
            err,
            LabelKeyError::InvalidChar { ch: '_', offset: 3 }
        ));
    }

    // ── LabelValue ──────────────────────────────────────────────────────────

    #[test]
    fn label_value_accepts_arbitrary_utf8() {
        LabelValue::new("hello world — émoji 🚀").unwrap();
        LabelValue::new("").unwrap();
    }

    #[test]
    fn label_value_rejects_nul() {
        let err = LabelValue::new("foo\0bar").unwrap_err();
        assert!(matches!(err, LabelValueError::NulByte { offset: 3 }));
    }

    // ── EnvVarName ──────────────────────────────────────────────────────────

    #[test]
    fn env_var_name_accepts_canonical() {
        EnvVarName::new("PATH").unwrap();
        EnvVarName::new("_LEADING_UNDERSCORE").unwrap();
        EnvVarName::new("With_Mixed_Case_99").unwrap();
    }

    #[test]
    fn env_var_name_rejects_empty() {
        assert!(matches!(EnvVarName::new(""), Err(EnvVarNameError::Empty)));
    }

    #[test]
    fn env_var_name_rejects_leading_digit() {
        let err = EnvVarName::new("2BAD").unwrap_err();
        assert!(matches!(
            err,
            EnvVarNameError::InvalidLeadingChar { ch: '2' }
        ));
        assert_eq!(err.offset(), Some(0));
    }

    #[test]
    fn env_var_name_rejects_dash() {
        let err = EnvVarName::new("HAS-DASH").unwrap_err();
        assert!(matches!(
            err,
            EnvVarNameError::InvalidChar { ch: '-', offset: 3 }
        ));
    }

    // ── EnvVarValue ─────────────────────────────────────────────────────────

    #[test]
    fn env_var_value_accepts_anything_utf8() {
        EnvVarValue::new("/usr/bin:/usr/local/bin").unwrap();
        EnvVarValue::new("").unwrap();
        EnvVarValue::new("éñ ✨").unwrap();
    }

    #[test]
    fn env_var_value_rejects_nul() {
        let err = EnvVarValue::new("a\0b").unwrap_err();
        assert!(matches!(err, EnvVarValueError::NulByte { offset: 1 }));
    }

    // ── StageName ───────────────────────────────────────────────────────────

    #[test]
    fn stage_name_accepts_identifiers() {
        StageName::new("builder").unwrap();
        StageName::new("runtime-stage").unwrap();
        StageName::new("_internal").unwrap();
        StageName::new("S1").unwrap();
    }

    #[test]
    fn stage_name_rejects_leading_digit() {
        let err = StageName::new("1stage").unwrap_err();
        assert!(matches!(
            err,
            StageNameError::InvalidLeadingChar { ch: '1' }
        ));
    }

    #[test]
    fn stage_name_rejects_dot() {
        let err = StageName::new("stage.one").unwrap_err();
        assert!(matches!(
            err,
            StageNameError::InvalidChar { ch: '.', offset: 5 }
        ));
    }

    // ── SecretId ────────────────────────────────────────────────────────────

    #[test]
    fn secret_id_accepts_identifier() {
        SecretId::new("signing-key").unwrap();
    }

    #[test]
    fn secret_id_rejects_slash() {
        let err = SecretId::new("group/key").unwrap_err();
        assert!(matches!(err, SecretIdError::InvalidChar { ch: '/', .. }));
    }

    // ── ServiceUnitName ─────────────────────────────────────────────────────

    #[test]
    fn service_unit_name_no_suffix_is_bare() {
        let u = ServiceUnitName::new("nginx").unwrap();
        assert_eq!(u.as_str(), "nginx");
        assert_eq!(u.bare_name(), "nginx");
        assert_eq!(u.suffix(), None);
        assert_eq!(u.with_default_suffix(UnitSuffix::Service), "nginx.service");
    }

    #[test]
    fn service_unit_name_with_service_suffix() {
        let u = ServiceUnitName::new("nginx.service").unwrap();
        assert_eq!(u.as_str(), "nginx.service");
        assert_eq!(u.bare_name(), "nginx");
        assert_eq!(u.suffix(), Some(UnitSuffix::Service));
        assert_eq!(u.with_default_suffix(UnitSuffix::Service), "nginx.service");
    }

    #[test]
    fn service_unit_name_with_instance() {
        let u = ServiceUnitName::new("getty@tty1.service").unwrap();
        assert_eq!(u.bare_name(), "getty@tty1");
        assert_eq!(u.suffix(), Some(UnitSuffix::Service));
    }

    #[test]
    fn service_unit_name_accepts_all_known_types() {
        for s in [
            "x.service",
            "x.socket",
            "x.timer",
            "x.target",
            "x.path",
            "x.mount",
            "x.device",
            "x.swap",
            "x.slice",
            "x.scope",
            "x.automount",
        ] {
            ServiceUnitName::new(s).unwrap_or_else(|e| panic!("`{s}` should parse: {e}"));
        }
    }

    #[test]
    fn service_unit_name_rejects_unknown_suffix() {
        let err = ServiceUnitName::new("nginx.serivce").unwrap_err();
        assert!(matches!(
            err,
            ServiceUnitNameError::UnknownSuffix { ref suffix, .. } if suffix == "serivce"
        ));
        assert_eq!(err.offset(), Some(6));
    }

    #[test]
    fn service_unit_name_rejects_invalid_char() {
        let err = ServiceUnitName::new("nginx!service").unwrap_err();
        assert!(matches!(
            err,
            ServiceUnitNameError::InvalidChar { ch: '!', .. }
        ));
    }

    #[test]
    fn service_unit_name_rejects_empty() {
        assert!(matches!(
            ServiceUnitName::new(""),
            Err(ServiceUnitNameError::Empty)
        ));
    }

    #[test]
    fn service_unit_name_rejects_empty_bare_name() {
        assert!(matches!(
            ServiceUnitName::new(".service"),
            Err(ServiceUnitNameError::EmptyBareName)
        ));
    }

    // ── Username ────────────────────────────────────────────────────────────

    #[test]
    fn username_accepts_login_name() {
        Username::new("nginx").unwrap();
        Username::new("_systemd").unwrap();
        Username::new("a").unwrap();
    }

    #[test]
    fn username_accepts_trailing_dollar() {
        Username::new("nobody$").unwrap();
    }

    #[test]
    fn username_accepts_numeric_uid() {
        Username::new("0").unwrap();
        Username::new("1000").unwrap();
        Username::new("4294967295").unwrap();
    }

    #[test]
    fn username_accepts_user_group() {
        Username::new("nginx:nginx").unwrap();
        Username::new("0:0").unwrap();
        Username::new("nginx:1000").unwrap();
        Username::new("1000:wheel").unwrap();
    }

    #[test]
    fn username_rejects_empty() {
        assert!(matches!(Username::new(""), Err(UsernameError::Empty)));
    }

    #[test]
    fn username_rejects_leading_digit_in_login() {
        // "9nginx" — not all-digit, so treated as login name and rejected
        // by the leading-char rule.
        let err = Username::new("9nginx").unwrap_err();
        assert!(matches!(
            err,
            UsernameError::InvalidLeadingChar { ch: '9', offset: 0 }
        ));
    }

    #[test]
    fn username_rejects_uppercase() {
        let err = Username::new("Nginx").unwrap_err();
        assert!(matches!(
            err,
            UsernameError::InvalidLeadingChar { ch: 'N', .. }
        ));
    }

    #[test]
    fn username_rejects_dash_start() {
        let err = Username::new("-bad").unwrap_err();
        assert!(matches!(
            err,
            UsernameError::InvalidLeadingChar { ch: '-', .. }
        ));
    }

    #[test]
    fn username_rejects_too_long() {
        let long = "a".repeat(33);
        let err = Username::new(long).unwrap_err();
        assert!(matches!(err, UsernameError::TooLong { len: 33, .. }));
    }

    #[test]
    fn username_rejects_empty_group() {
        let err = Username::new("nginx:").unwrap_err();
        assert!(matches!(err, UsernameError::EmptyGroup { offset: 6 }));
    }

    #[test]
    fn username_rejects_empty_user() {
        let err = Username::new(":wheel").unwrap_err();
        assert!(matches!(err, UsernameError::EmptyUser));
    }

    #[test]
    fn username_rejects_numeric_overflow() {
        let err = Username::new("9999999999").unwrap_err();
        assert!(matches!(err, UsernameError::NumericOverflow { .. }));
    }

    #[test]
    fn username_rejects_invalid_char_in_group() {
        let err = Username::new("nginx:bad/group").unwrap_err();
        assert!(matches!(
            err,
            UsernameError::InvalidChar { ch: '/', offset: 9 }
        ));
    }
}
