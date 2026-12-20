//! Secret values in memory (PLAN section 7.7).
//!
//! A value is held as a [`Secret`], whose `Debug` and `Display` print `<redacted>`. Errors name the
//! key path and the secret or variable, never a value. The secrets themselves are in the secret
//! store ([`crate::secrets`]); `secrets.toml` and the references to it are only read to import
//! them ([`legacy`](super::legacy)).

use std::fmt;

/// What a [`Secret`] prints instead of its value.
pub const REDACTED: &str = "<redacted>";

/// A credential: a value from the secret store, a credential key such as `auth`, or a value a
/// legacy reference resolved to. `Debug` and `Display` print `<redacted>`; [`Secret::expose`] is
/// the only way to the value.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    /// Wraps `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The value. Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

/// Secret values shorter than this many bytes are left alone by [`scrub`]. A value that short
/// (a port, a flag, `1`) would turn every matching character or number in ordinary text into
/// `<redacted>`, garbling the message, and a value that short protects nothing anyway.
pub const MIN_SCRUB_LEN: usize = 4;

/// `text` with every occurrence of any of `secrets` replaced by `<redacted>`: for text built from
/// secret values that Doozers logs or shows, such as a plugin's `Configure` error or a plugin's or
/// MCP server's stderr (whose credentials are `auth`, toolset `env`, and `config` values).
///
/// One pass from left to right; at each position the longest matching value wins, so a value
/// containing another is replaced whole and an inserted `<redacted>` is never matched again.
/// Values shorter than [`MIN_SCRUB_LEN`] are skipped.
pub fn scrub(text: &str, secrets: &[&Secret]) -> String {
    let mut values: Vec<&str> = secrets
        .iter()
        .map(|s| s.expose())
        .filter(|v| v.len() >= MIN_SCRUB_LEN)
        .collect();
    if values.is_empty() {
        return text.to_owned();
    }
    values.sort_unstable_by_key(|v| std::cmp::Reverse(v.len()));
    values.dedup();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if let Some(value) = values.iter().find(|v| rest.starts_with(**v)) {
            out.push_str(REDACTED);
            rest = &rest[value.len()..];
        } else {
            out.push(c);
            rest = &rest[c.len_utf8()..];
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_replaces_in_one_pass_longest_first() {
        let s = |v: &str| Secret::new(v);
        let (long, short, inner, tiny) = (s("sk-long-value"), s("long"), s("abcd"), s("1"));
        let all = [&long, &short, &inner, &tiny];
        let cases = [
            ("key sk-long-value!", "key <redacted>!"),
            // The longer value wins where both match; the shorter still matches elsewhere.
            ("sk-long-value and long", "<redacted> and <redacted>"),
            // Adjacent and repeated values.
            ("abcdabcd long", "<redacted><redacted> <redacted>"),
            // `<redacted>` itself is never rescanned, and short values are left alone.
            ("port 1, count 11", "port 1, count 11"),
            ("é abcd é", "é <redacted> é"),
            ("nothing here", "nothing here"),
        ];
        for (text, expected) in cases {
            assert_eq!(scrub(text, &all), expected, "{text}");
        }
        // A value that is a substring of `<redacted>` doesn't garble earlier replacements.
        let red = s("dact");
        assert_eq!(scrub("dact abcd", &[&inner, &red]), "<redacted> <redacted>");
        assert_eq!(scrub("x", &[]), "x");
    }

    #[test]
    fn secret_redacts_debug_and_display() {
        let secret = Secret::new("sk-live-123");
        assert_eq!(format!("{secret:?}"), "<redacted>");
        assert_eq!(format!("{secret}"), "<redacted>");
        assert_eq!(format!("{:?}", Some(&secret)), "Some(<redacted>)");
        assert_eq!(secret.expose(), "sk-live-123");
    }
}
