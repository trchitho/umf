//! Unit tests for the `host` module.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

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
