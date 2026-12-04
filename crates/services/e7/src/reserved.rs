//! Reserved-name rules: nobody but the platform may look official.
//!
//! Normalisation lower-cases and drops separators so `Sys_Tem`, `a.d.m.i-n`
//! or `E7 管家` cannot slip through. The default lists live here and can be
//! overridden with the env vars `E7_RESERVED_NAMES_SUBSTRING` and
//! `E7_RESERVED_NAMES_EXACT` (comma separated).

use std::sync::LazyLock;

const DEFAULT_SUBSTRING: &[&str] = &["system", "admin", "administrator", "官方", "e7管家"];
const DEFAULT_EXACT: &[&str] = &[
    "e7", "root", "help", "mod", "moderator", "support", "staff", "systembot", "administrator",
    "官方", "e7管家",
];

static SUBSTRING: LazyLock<Vec<String>> =
    LazyLock::new(|| list_from_env("E7_RESERVED_NAMES_SUBSTRING", DEFAULT_SUBSTRING));
static EXACT: LazyLock<Vec<String>> =
    LazyLock::new(|| list_from_env("E7_RESERVED_NAMES_EXACT", DEFAULT_EXACT));

fn list_from_env(key: &str, default: &'static [&'static str]) -> Vec<String> {
    match std::env::var(key) {
        Ok(value) if !value.trim().is_empty() => value
            .split(',')
            .map(|part| normalise(part))
            .filter(|part| !part.is_empty())
            .collect(),
        _ => default.iter().map(|part| normalise(part)).collect(),
    }
}

/// Lower-case and drop common separators / whitespace.
pub fn normalise(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '_' | '.' | '-' | ' ' | '\u{3000}'))
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Returns the reserved token the name collides with, if any.
pub fn check(name: &str) -> Option<String> {
    let needle = normalise(name);
    if needle.is_empty() {
        return None;
    }
    EXACT
        .iter()
        .find(|token| token.as_str() == needle)
        .or_else(|| SUBSTRING.iter().find(|token| needle.contains(token.as_str())))
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catches_separators_and_case() {
        assert!(check("Sys_Tem").is_some());
        assert!(check("a.d.m.i.n").is_some());
        assert!(check("E7 管家").is_some());
        assert!(check("game7").is_none());
        assert!(check("player").is_none());
    }
}
