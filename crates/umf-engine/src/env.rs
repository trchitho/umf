//! Environment-variable list utilities shared across the engine.
//!
//! Both the image-run path ([`crate::run`]) and the build-step backend
//! ([`crate::backends`]) merge a base environment with caller-supplied
//! overrides. They previously carried separate `merge_env` copies with
//! *divergent* ordering semantics — a replaced key kept its position on
//! one path but jumped to the tail on the other — so a `RUN` step and an
//! `umf run` invocation could order `$PATH` differently. This module is
//! the single source of truth.

/// Merge a base environment (left) with caller overrides (right).
///
/// An override `KEY=...` whose key matches an existing entry replaces that
/// entry **in place**, preserving its relative position; a novel key is
/// appended. Override order among novel keys is preserved. An entry without
/// a `=` is treated as a bare key and appended unchanged (matching how
/// `docker run` tolerates malformed `--env` strings).
pub(crate) fn merge_env(
    base: Vec<String>,
    overrides: impl IntoIterator<Item = String>,
) -> Vec<String> {
    let mut out = base;
    for o in overrides {
        let Some(key) = o.split('=').next() else {
            continue;
        };
        let prefix = format!("{key}=");
        if let Some(existing) = out.iter_mut().find(|e| e.starts_with(&prefix)) {
            *existing = o;
        } else {
            out.push(o);
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn env_override_replaces_matching_key() {
        let merged = merge_env(
            vec!["PATH=/usr/bin".into(), "FOO=bar".into()],
            vec!["FOO=baz".into()],
        );
        assert_eq!(merged, vec!["PATH=/usr/bin", "FOO=baz"]);
    }

    #[test]
    fn env_override_appends_new_key() {
        let merged = merge_env(
            vec!["PATH=/usr/bin".into()],
            vec!["FOO=bar".into(), "BAR=baz".into()],
        );
        assert_eq!(merged, vec!["PATH=/usr/bin", "FOO=bar", "BAR=baz"]);
    }

    #[test]
    fn env_override_preserves_image_relative_order() {
        let merged = merge_env(
            vec!["A=1".into(), "B=2".into(), "C=3".into()],
            vec!["B=replaced".into(), "D=4".into()],
        );
        assert_eq!(merged, vec!["A=1", "B=replaced", "C=3", "D=4"]);
    }

    #[test]
    fn malformed_override_without_equals_is_appended_unchanged() {
        // No `=` ⇒ not a valid env entry; we treat the whole string as the
        // key and append it (matching `docker run`'s tolerance). The point
        // of the test is that a malformed entry never derails a following
        // well-formed one.
        let merged = merge_env(vec!["A=1".into()], vec!["NOEQUALS".into(), "B=2".into()]);
        assert!(merged.contains(&"A=1".to_string()));
        assert!(merged.contains(&"B=2".to_string()));
    }
}
