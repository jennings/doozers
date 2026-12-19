//! Durations (`"30s"`, `"10m"`, `"1h30m"`) and byte sizes (`52428800`, `"50 MiB"`), written the
//! way `doozers.toml` writes them, so a plugin's `config` table reads like the core's own.
//!
//! ```
//! use doozers_plugin_sdk::config::{ByteSize, HumanDuration};
//!
//! #[derive(serde::Deserialize)]
//! struct Config {
//!     poll_interval: HumanDuration,
//!     max_size: ByteSize,
//! }
//!
//! let config: Config =
//!     serde_json::from_value(serde_json::json!({"poll_interval": "1m30s", "max_size": "5 MiB"}))
//!         .unwrap();
//! assert_eq!(config.poll_interval.0.as_secs(), 90);
//! assert_eq!(config.max_size.0, 5 << 20);
//! ```

use std::fmt;
use std::time::Duration;

pub use doozers_types::{parse_duration, parse_size};

use serde::Deserialize;
use serde::de::{self, Deserializer, Visitor};

/// A duration in config, written as a string ([`parse_duration`]). The field is the duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HumanDuration(pub Duration);

impl<'de> Deserialize<'de> for HumanDuration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        parse_duration(&text).map(Self).map_err(de::Error::custom)
    }
}

/// A byte size in config: an integer number of bytes or a string ([`parse_size`]). The field is
/// the number of bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteSize(pub u64);

impl<'de> Deserialize<'de> for ByteSize {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct SizeVisitor;

        impl Visitor<'_> for SizeVisitor {
            type Value = ByteSize;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a number of bytes or a size such as \"50 MiB\"")
            }

            fn visit_i64<E: de::Error>(self, v: i64) -> Result<ByteSize, E> {
                u64::try_from(v)
                    .map(ByteSize)
                    .map_err(|_| E::custom("a size can't be negative"))
            }

            fn visit_u64<E: de::Error>(self, v: u64) -> Result<ByteSize, E> {
                Ok(ByteSize(v))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<ByteSize, E> {
                parse_size(v).map(ByteSize).map_err(E::custom)
            }
        }

        deserializer.deserialize_any(SizeVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct Doc {
        d: Option<HumanDuration>,
        s: Option<ByteSize>,
    }

    #[test]
    fn deserialize_from_toml() {
        let doc: Doc = toml::from_str("d = \"1h\"\ns = 1024").unwrap();
        assert_eq!(doc.d, Some(HumanDuration(Duration::from_secs(3600))));
        assert_eq!(doc.s, Some(ByteSize(1024)));
        let doc: Doc = toml::from_str("s = \"1 KiB\"").unwrap();
        assert_eq!(doc.s, Some(ByteSize(1024)));
        let err = toml::from_str::<Doc>("s = -1").unwrap_err();
        assert!(err.message().contains("negative"), "{err}");
        let err = toml::from_str::<Doc>("d = 30").unwrap_err();
        assert!(err.message().contains("expected a string"), "{err}");
        let err = toml::from_str::<Doc>("d = \"30\"").unwrap_err();
        assert!(err.message().contains("invalid duration"), "{err}");
    }
}
