//! Redaction for command lines and captured text before they are stored or exported.
//!
//! Literal secrets are matched exactly and credential-shaped patterns are replaced
//! with the fixed marker [`REDACTED`]. Empty secret strings are ignored.

use regex::{Captures, Regex};
use std::sync::OnceLock;

/// Marker substituted for every redacted literal or credential-shaped value.
pub const REDACTED: &str = "***";

/// Redact configured secret values and common credential shapes from arbitrary text.
///
/// The input may be a command line, stdout/stderr, an HTTP excerpt, or a larger blob.
/// Matching is deliberately textual rather than format-specific: every exact occurrence
/// of every non-empty secret is replaced first, then the JSON-key and token patterns
/// from PLAN.md §6.11 are applied. Pattern replacement removes the whole matched
/// credential shape, including the `Bearer` scheme word. JSON keys use the exact
/// spellings listed in §6.11 because JSON object keys are case-sensitive.
pub fn redact_text<S: AsRef<str>>(text: &str, secrets: &[S]) -> String {
    let mut out = text.to_owned();

    // Longer secrets first keeps overlapping configured values deterministic.
    let mut secret_values: Vec<&str> = secrets
        .iter()
        .map(AsRef::as_ref)
        .filter(|secret| !secret.is_empty())
        .collect();
    secret_values.sort_by_key(|b| std::cmp::Reverse(b.len()));

    for secret in secret_values {
        out = out.replace(secret, REDACTED);
    }

    out = redact_json_key_values(&out);
    credential_regex().replace_all(&out, REDACTED).into_owned()
}

/// Redact every element of an argv array while preserving its structure.
pub fn redact_argv<A, S>(argv: &[A], secrets: &[S]) -> Vec<String>
where
    A: AsRef<str>,
    S: AsRef<str>,
{
    argv.iter()
        .map(|arg| redact_text(arg.as_ref(), secrets))
        .collect()
}

/// Build a safe human-readable command line from argv after redaction.
///
/// Arguments are POSIX-shell-style quoted so whitespace and metacharacters cannot
/// change the visual argument boundaries. This string is for display and storage,
/// not for execution.
pub fn safe_command_display<A, S>(argv: &[A], secrets: &[S]) -> String
where
    A: AsRef<str>,
    S: AsRef<str>,
{
    redact_argv(argv, secrets)
        .iter()
        .map(|arg| shell_quote(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quote one argument using POSIX shell single-quote escaping.
///
/// Arguments made only of shell-safe characters are returned unchanged. Empty
/// arguments become `''`; embedded single quotes become the standard `'\''` form.
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty() && arg.bytes().all(is_shell_safe_byte) {
        return arg.to_owned();
    }

    let mut quoted = String::with_capacity(arg.len() + 2);
    quoted.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn is_shell_safe_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'a'..=b'z'
            | b'A'..=b'Z'
            | b'0'..=b'9'
            | b'_'
            | b'-'
            | b'+'
            | b'='
            | b','
            | b'.'
            | b'/'
            | b':'
            | b'@'
            | b'%'
    )
}

fn redact_json_key_values(text: &str) -> String {
    json_key_regex()
        .replace_all(text, |captures: &Captures<'_>| {
            format!("{}{}{}", &captures[1], REDACTED, &captures[3])
        })
        .into_owned()
}

fn credential_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"Bearer\s+[A-Za-z0-9._~+/=-]{8,}|\bsk-[A-Za-z0-9_-]{8,}|\b(?:ccrt|ccsk|tsdiag|tsvops)_[A-Za-z0-9_-]{8,}|\bxai-[A-Za-z0-9_-]{8,}",
        )
        .expect("credential redaction regex must compile")
    })
}

fn json_key_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r#"("(?:api_key|apiKey|authorization|x-api-key)"\s*:\s*")([^"\\]*(?:\\.[^"\\]*)*)(")"#,
        )
        .expect("JSON key redaction regex must compile")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_secrets() -> [&'static str; 0] {
        []
    }

    #[test]
    fn replaces_every_occurrence_of_literal_secrets() {
        let secrets = ["alpha-token", "", "shared-key"];
        assert_eq!(
            redact_text(
                "alpha-token alpha-token; Authorization: shared-key",
                &secrets
            ),
            "*** ***; Authorization: ***"
        );
    }

    #[test]
    fn ignores_empty_secret_strings() {
        let secrets = [""];
        assert_eq!(redact_text("nothing to hide", &secrets), "nothing to hide");
    }

    #[test]
    fn longer_overlapping_secret_wins() {
        let secrets = ["cdef", "abcdef"];
        assert_eq!(redact_text("abcdef", &secrets), "***");
    }

    #[test]
    fn redacts_bearer_credentials() {
        assert_eq!(
            redact_text("Authorization: Bearer abcdefgh\nnext", &no_secrets()),
            "Authorization: ***\nnext"
        );
        assert_eq!(redact_text("Bearer A+B/c_d.e~f=-=", &no_secrets()), "***");
    }

    #[test]
    fn bearer_requires_at_least_eight_token_characters() {
        assert_eq!(
            redact_text("Bearer abcdefg", &no_secrets()),
            "Bearer abcdefg"
        );
    }

    #[test]
    fn redacts_common_key_prefixes() {
        for key in ["sk-abcdefgh", "ccrt_abcdefgh", "xai-abcdefgh"] {
            assert_eq!(redact_text(key, &no_secrets()), "***");
        }
    }

    #[test]
    fn key_prefixes_obey_word_boundaries_and_minimum_length() {
        assert_eq!(
            redact_text("zsk-abcdefgh sk-abcdefg", &no_secrets()),
            "zsk-abcdefgh sk-abcdefg"
        );
    }

    #[test]
    fn redacts_json_key_fields() {
        for key in ["api_key", "apiKey", "authorization", "x-api-key"] {
            let input = format!(r#"{{"{key}":"secret-value","other":"unchanged"}}"#);
            let expected = format!(r#"{{"{key}":"***","other":"unchanged"}}"#);
            assert_eq!(redact_text(&input, &no_secrets()), expected);
        }
    }

    #[test]
    fn json_key_matching_uses_the_listed_exact_key_spellings() {
        assert_eq!(
            redact_text(r#"{"API_KEY":"secret-value"}"#, &no_secrets()),
            r#"{"API_KEY":"secret-value"}"#
        );
    }

    #[test]
    fn json_key_redaction_handles_escaped_quotes_in_values() {
        assert_eq!(
            redact_text(r#"{"api_key":"abc\"def"}"#, &no_secrets()),
            r#"{"api_key":"***"}"#
        );
    }

    #[test]
    fn redacts_json_inside_larger_output() {
        let input = r#"stderr: {"authorization":"Bearer abcdefgh"} trailing"#;
        assert_eq!(
            redact_text(input, &no_secrets()),
            r#"stderr: {"authorization":"***"} trailing"#
        );
    }

    #[test]
    fn redacts_each_argv_element_and_preserves_len() {
        let argv = [
            "/usr/local/bin/agent",
            "--api-key",
            "sk-abcdefgh",
            "unchanged",
        ];
        let secrets = ["configured-secret"];
        let redacted = redact_argv(&argv, &secrets);
        assert_eq!(redacted.len(), argv.len());
        assert_eq!(
            redacted,
            vec![
                "/usr/local/bin/agent".to_string(),
                "--api-key".to_string(),
                "***".to_string(),
                "unchanged".to_string(),
            ]
        );
    }

    #[test]
    fn redacts_secret_embedded_in_an_argv_assignment() {
        let argv = ["agent", "--api-key=configured-secret"];
        let secrets = ["configured-secret"];
        assert_eq!(
            redact_argv(&argv, &secrets),
            vec!["agent".to_string(), "--api-key=***".to_string()]
        );
    }

    #[test]
    fn safe_command_display_redacts_and_quotes_arguments() {
        let argv = [
            "/bin/agent",
            "--token",
            "sk-abcdefgh",
            "two words",
            "it's",
            "",
        ];
        assert_eq!(
            safe_command_display(&argv, &no_secrets()),
            "/bin/agent --token '***' 'two words' 'it'\\''s' ''"
        );
    }

    #[test]
    fn shell_safe_arguments_are_not_quoted() {
        assert_eq!(shell_quote("abcXYZ_012-+=,./:@%"), "abcXYZ_012-+=,./:@%");
    }
}
