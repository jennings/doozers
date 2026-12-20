//! The settings and identities in the user guide match the plugin.

use doozers_channel_discord::config::{Config, Settings};

const DISCORD: &str = include_str!("../../../Docs/user/discord.md");

#[test]
fn the_guide_shows_the_documented_defaults_and_limits() {
    // The settings table states these; the plugin's constants are the source.
    let config: Config = serde_json::from_value(serde_json::json!({ "token": "t" })).unwrap();
    let settings = Settings::new(config).unwrap();
    assert_eq!(settings.max_blob, 50 * 1024 * 1024);
    assert_eq!(settings.catch_up_max_age.as_secs(), 24 * 60 * 60);
    assert!(DISCORD.contains("`\"50 MiB\"`"));
    assert!(DISCORD.contains("`\"24h\"`"));

    // The longest age the guide allows is accepted, and anything above it is refused.
    for (age, ok) in [("30d", true), ("0s", true), ("720h", true), ("31d", false)] {
        let config: Config =
            serde_json::from_value(serde_json::json!({ "token": "t", "catch_up_max_age": age }))
                .unwrap();
        assert_eq!(Settings::new(config).is_ok(), ok, "{age}");
    }
    assert!(DISCORD.contains("at most `\"30d\"`"));
}

/// The `discord:<id>` identities in the guide's inline code.
fn identities(markdown: &str) -> Vec<&str> {
    markdown
        .split('`')
        .skip(1)
        .step_by(2)
        .filter(|span| {
            span.len() > "discord:".len()
                && span.starts_with("discord:")
                && !span.contains(['<', ' '])
        })
        .collect()
}

#[test]
fn the_identities_in_the_guide_have_the_form_the_plugin_reports() {
    let seen = identities(DISCORD);
    for identity in &seen {
        let native = identity
            .strip_prefix("discord:")
            .unwrap_or_else(|| panic!("{identity}: not in the discord namespace"));
        // A snowflake: decimal digits, no leading zero, and it fits 64 bits.
        assert!(!native.starts_with('0'), "{identity}");
        assert!(native.bytes().all(|b| b.is_ascii_digit()), "{identity}");
        assert!(native.parse::<u64>().is_ok(), "{identity}");
    }
    assert!(!seen.is_empty());
}
