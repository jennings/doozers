//! The language and locale a user sets: BCP 47 language tags such as `fr`, `pt-BR`, and `en-US`.
//! [`canonical`] checks a tag is well formed as RFC 5646 section 2.2.9 defines it, a structural
//! check that doesn't consult the IANA registry, and returns it in the canonical case of section
//! 2.1.1. [`LANGUAGES`] and [`LOCALES`] are the common tags the forms suggest.
//!
//! Design: `Docs/technical/web-channel.md#account-page`.

use std::fmt::Write as _;
use std::sync::LazyLock;

/// The longest tag accepted: the 35 characters RFC 5646 section 4.4.1 says applications should
/// support.
pub const MAX_TAG_CHARS: usize = 35;

/// Checks that `tag` is a well-formed BCP 47 language tag and returns it in canonical case:
/// language lowercase, script title case, region uppercase, everything else lowercase.
///
/// The grammar is `langtag` (language, extended language subtags, script, region, variants,
/// extensions, and a private use section) or a tag that is only a private use section. It is
/// stricter than RFC 5646 in two ways: the language is 2 or 3 letters (the grammar also allows 4
/// reserved letters and 5 to 8 for a registered language subtag, none of which exists, so `english`
/// is refused), and the irregular grandfathered tags (`i-klingon`, `en-GB-oed`) are refused.
///
/// # Errors
///
/// Why the tag isn't well formed, in words for a form.
pub fn canonical(tag: &str) -> Result<String, String> {
    let bad = |why: &str| format!("{tag:?} is not a well-formed language tag: {why}");
    if tag.is_empty() {
        return Err(bad("it is empty"));
    }
    if tag.chars().count() > MAX_TAG_CHARS {
        return Err(bad(&format!(
            "it is longer than {MAX_TAG_CHARS} characters"
        )));
    }
    if !tag.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(bad("it may contain only letters, digits, and hyphens"));
    }
    let subtags: Vec<&str> = tag.split('-').collect();
    if subtags
        .iter()
        .any(|subtag| subtag.is_empty() || subtag.len() > 8)
    {
        return Err(bad("each part between hyphens is 1 to 8 characters"));
    }

    let alpha = |s: &str| s.bytes().all(|b| b.is_ascii_alphabetic());
    let digit = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mut out: Vec<String> = Vec::with_capacity(subtags.len());
    let mut i = 0;

    if subtags[0].eq_ignore_ascii_case("x") {
        // A tag that is only private use.
    } else {
        let language = subtags[0];
        if !alpha(language) || !(2..=3).contains(&language.len()) {
            return Err(bad(
                "it starts with a language of 2 or 3 letters, such as fr",
            ));
        }
        out.push(language.to_ascii_lowercase());
        i = 1;
        // Up to three extended language subtags.
        let mut extlangs = 0;
        while extlangs < 3 && i < subtags.len() && subtags[i].len() == 3 && alpha(subtags[i]) {
            out.push(subtags[i].to_ascii_lowercase());
            extlangs += 1;
            i += 1;
        }
        if i < subtags.len() && subtags[i].len() == 4 && alpha(subtags[i]) {
            let script = subtags[i].to_ascii_lowercase();
            let mut chars = script.chars();
            let first = chars.next().map(|c| c.to_ascii_uppercase());
            out.push(first.into_iter().chain(chars).collect());
            i += 1;
        }
        if i < subtags.len()
            && ((subtags[i].len() == 2 && alpha(subtags[i]))
                || (subtags[i].len() == 3 && digit(subtags[i])))
        {
            out.push(subtags[i].to_ascii_uppercase());
            i += 1;
        }
        while i < subtags.len() && is_variant(subtags[i]) {
            out.push(subtags[i].to_ascii_lowercase());
            i += 1;
        }
        // Extensions: a singleton other than x, then one or more subtags of 2 to 8 characters.
        while i < subtags.len() {
            let singleton = subtags[i];
            if singleton.len() != 1 || singleton.eq_ignore_ascii_case("x") {
                break;
            }
            out.push(singleton.to_ascii_lowercase());
            i += 1;
            let start = i;
            while i < subtags.len() && subtags[i].len() >= 2 {
                out.push(subtags[i].to_ascii_lowercase());
                i += 1;
            }
            if i == start {
                return Err(bad(&format!(
                    "the extension {singleton:?} needs at least one part of 2 to 8 characters after it"
                )));
            }
        }
    }

    if i < subtags.len() && subtags[i].eq_ignore_ascii_case("x") {
        out.push("x".to_owned());
        i += 1;
        let start = i;
        while i < subtags.len() {
            out.push(subtags[i].to_ascii_lowercase());
            i += 1;
        }
        if i == start {
            return Err(bad(
                "the private use part x needs at least one part after it",
            ));
        }
    }
    if i < subtags.len() {
        return Err(bad(&format!(
            "the part {:?} is out of place: the order is language, script, region, variants, extensions, then x-private use",
            subtags[i]
        )));
    }
    Ok(out.join("-"))
}

/// A variant subtag: 5 to 8 letters and digits, or 4 characters that start with a digit.
fn is_variant(subtag: &str) -> bool {
    let alphanumeric = subtag.bytes().all(|b| b.is_ascii_alphanumeric());
    alphanumeric
        && (matches!(subtag.len(), 5..=8)
            || (subtag.len() == 4 && subtag.as_bytes()[0].is_ascii_digit()))
}

/// Common languages, as `(tag, English name)`, in the order the language field suggests them.
pub const LANGUAGES: &[(&str, &str)] = &[
    ("ar", "Arabic"),
    ("bg", "Bulgarian"),
    ("bn", "Bengali"),
    ("ca", "Catalan"),
    ("cs", "Czech"),
    ("da", "Danish"),
    ("de", "German"),
    ("el", "Greek"),
    ("en", "English"),
    ("en-AU", "English (Australia)"),
    ("en-GB", "English (United Kingdom)"),
    ("en-US", "English (United States)"),
    ("es", "Spanish"),
    ("es-419", "Spanish (Latin America)"),
    ("et", "Estonian"),
    ("fa", "Persian"),
    ("fi", "Finnish"),
    ("fil", "Filipino"),
    ("fr", "French"),
    ("fr-CA", "French (Canada)"),
    ("he", "Hebrew"),
    ("hi", "Hindi"),
    ("hr", "Croatian"),
    ("hu", "Hungarian"),
    ("id", "Indonesian"),
    ("it", "Italian"),
    ("ja", "Japanese"),
    ("ko", "Korean"),
    ("lt", "Lithuanian"),
    ("lv", "Latvian"),
    ("ms", "Malay"),
    ("nb", "Norwegian Bokmål"),
    ("nl", "Dutch"),
    ("pl", "Polish"),
    ("pt", "Portuguese"),
    ("pt-BR", "Portuguese (Brazil)"),
    ("pt-PT", "Portuguese (Portugal)"),
    ("ro", "Romanian"),
    ("ru", "Russian"),
    ("sk", "Slovak"),
    ("sl", "Slovenian"),
    ("sr", "Serbian"),
    ("sv", "Swedish"),
    ("sw", "Swahili"),
    ("ta", "Tamil"),
    ("th", "Thai"),
    ("tr", "Turkish"),
    ("uk", "Ukrainian"),
    ("ur", "Urdu"),
    ("vi", "Vietnamese"),
    ("zh-Hans", "Chinese (Simplified)"),
    ("zh-Hant", "Chinese (Traditional)"),
];

/// Common locales, as `(tag, English name)`, in the order the locale field suggests them.
pub const LOCALES: &[(&str, &str)] = &[
    ("ar-EG", "Arabic (Egypt)"),
    ("ar-SA", "Arabic (Saudi Arabia)"),
    ("bn-BD", "Bengali (Bangladesh)"),
    ("cs-CZ", "Czech (Czechia)"),
    ("da-DK", "Danish (Denmark)"),
    ("de-AT", "German (Austria)"),
    ("de-CH", "German (Switzerland)"),
    ("de-DE", "German (Germany)"),
    ("el-GR", "Greek (Greece)"),
    ("en-AU", "English (Australia)"),
    ("en-CA", "English (Canada)"),
    ("en-GB", "English (United Kingdom)"),
    ("en-IE", "English (Ireland)"),
    ("en-IN", "English (India)"),
    ("en-NZ", "English (New Zealand)"),
    ("en-US", "English (United States)"),
    ("en-ZA", "English (South Africa)"),
    ("es-AR", "Spanish (Argentina)"),
    ("es-CL", "Spanish (Chile)"),
    ("es-CO", "Spanish (Colombia)"),
    ("es-ES", "Spanish (Spain)"),
    ("es-MX", "Spanish (Mexico)"),
    ("fi-FI", "Finnish (Finland)"),
    ("fr-BE", "French (Belgium)"),
    ("fr-CA", "French (Canada)"),
    ("fr-CH", "French (Switzerland)"),
    ("fr-FR", "French (France)"),
    ("he-IL", "Hebrew (Israel)"),
    ("hi-IN", "Hindi (India)"),
    ("hu-HU", "Hungarian (Hungary)"),
    ("id-ID", "Indonesian (Indonesia)"),
    ("it-CH", "Italian (Switzerland)"),
    ("it-IT", "Italian (Italy)"),
    ("ja-JP", "Japanese (Japan)"),
    ("ko-KR", "Korean (South Korea)"),
    ("nb-NO", "Norwegian Bokmål (Norway)"),
    ("nl-BE", "Dutch (Belgium)"),
    ("nl-NL", "Dutch (Netherlands)"),
    ("pl-PL", "Polish (Poland)"),
    ("pt-BR", "Portuguese (Brazil)"),
    ("pt-PT", "Portuguese (Portugal)"),
    ("ro-RO", "Romanian (Romania)"),
    ("ru-RU", "Russian (Russia)"),
    ("sv-SE", "Swedish (Sweden)"),
    ("th-TH", "Thai (Thailand)"),
    ("tr-TR", "Turkish (Türkiye)"),
    ("uk-UA", "Ukrainian (Ukraine)"),
    ("vi-VN", "Vietnamese (Vietnam)"),
    ("zh-CN", "Chinese (China)"),
    ("zh-HK", "Chinese (Hong Kong)"),
    ("zh-TW", "Chinese (Taiwan)"),
];

/// `choices` as the `<option>` lines of a `<datalist>`: `<option value="fr">fr — French</option>`,
/// each escaped.
fn options_html(choices: &[(&str, &str)]) -> String {
    let mut html = String::new();
    for (tag, name) in choices {
        let Ok(tag) = askama::filters::escape(tag, askama::filters::Html);
        let Ok(name) = askama::filters::escape(name, askama::filters::Html);
        let _ = write!(html, "\n<option value=\"{tag}\">{tag} — {name}</option>");
    }
    html
}

/// [`LANGUAGES`] as `<option>` lines, rendered once. It is HTML, for a template's `|safe`.
pub(crate) fn language_options_html() -> &'static str {
    static OPTIONS: LazyLock<String> = LazyLock::new(|| options_html(LANGUAGES));
    &OPTIONS
}

/// [`LOCALES`] as `<option>` lines, rendered once. It is HTML, for a template's `|safe`.
pub(crate) fn locale_options_html() -> &'static str {
    static OPTIONS: LazyLock<String> = LazyLock::new(|| options_html(LOCALES));
    &OPTIONS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_formed_tags_come_back_in_canonical_case() {
        for (given, canonical_form) in [
            ("fr", "fr"),
            ("FR", "fr"),
            ("pt-br", "pt-BR"),
            ("PT-BR", "pt-BR"),
            ("en-us", "en-US"),
            ("zh-hant", "zh-Hant"),
            ("ZH-HANS-CN", "zh-Hans-CN"),
            ("es-419", "es-419"),
            ("sr-Latn-RS", "sr-Latn-RS"),
            ("zh-yue-HK", "zh-yue-HK"),
            ("sl-rozaj-biske", "sl-rozaj-biske"),
            ("de-DE-1996", "de-DE-1996"),
            ("de-CH-1901", "de-CH-1901"),
            ("en-a-bbb-x-a-ccc", "en-a-bbb-x-a-ccc"),
            ("EN-U-CA-Gregory", "en-u-ca-gregory"),
            ("de-DE-u-co-phonebk", "de-DE-u-co-phonebk"),
            ("en-t-fr-x-private", "en-t-fr-x-private"),
            ("x-Whatever", "x-whatever"),
            ("fil", "fil"),
            ("haw-US", "haw-US"),
            ("en-USA", "en-usa"),
        ] {
            assert_eq!(canonical(given).as_deref(), Ok(canonical_form), "{given}");
        }
    }

    #[test]
    fn malformed_tags_are_refused_with_why() {
        for bad in [
            "",
            " ",
            "f",
            "english-us",
            "toolonglang",
            "abcd-ef",
            "abcde",
            "en_US",
            "en US",
            "en-",
            "-en",
            "en--US",
            "en-US-",
            "1en",
            "en-1",
            "en-US-US",
            "en-Latn-Latn",
            "en-US-Latn",
            "en-a",
            "en-a-b",
            "en-x",
            "en-x-",
            "x",
            "x-",
            "en-x-toolongsubtag",
            "i-klingon",
            "fr\n",
            "fr\u{e9}",
            "fr\"; ignore",
            "en-US-abcdefghi",
            "en-abc-def-ghi-jkl",
            "fr-CA-x-aaaaaaaa-bbbbbbbb-cccccccc-dddd",
        ] {
            let err = canonical(bad).unwrap_err();
            assert!(
                err.contains("not a well-formed language tag"),
                "{bad:?}: {err}"
            );
        }
    }

    #[test]
    fn every_suggested_tag_is_well_formed_and_canonical() {
        for (tag, name) in LANGUAGES.iter().chain(LOCALES) {
            assert_eq!(canonical(tag).as_deref(), Ok(*tag), "{tag}");
            assert!(!name.is_empty());
        }
        let mut tags: Vec<_> = LANGUAGES.iter().map(|(tag, _)| tag).collect();
        let sorted = tags.is_sorted();
        tags.dedup();
        assert!(sorted && tags.len() == LANGUAGES.len());
        let mut tags: Vec<_> = LOCALES.iter().map(|(tag, _)| tag).collect();
        let sorted = tags.is_sorted();
        tags.dedup();
        assert!(sorted && tags.len() == LOCALES.len());
    }

    #[test]
    fn the_options_show_the_tag_with_its_english_name() {
        let html = language_options_html();
        assert_eq!(html.matches("<option ").count(), LANGUAGES.len());
        assert!(
            html.contains("\n<option value=\"fr\">fr — French</option>"),
            "{html}"
        );
        assert!(
            locale_options_html()
                .contains("\n<option value=\"pt-BR\">pt-BR — Portuguese (Brazil)</option>")
        );
    }
}
