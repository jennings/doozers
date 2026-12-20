//! An instance's free-form `config` table, which the core passes to the component as JSON in
//! `Configure` (PLAN section 7.7). The core checks nothing in it except that it converts to JSON;
//! the component validates the rest.
//!
//! A `{ secret = ... }` or `{ env = ... }` reference in it is resolved only for the one-time
//! import of the table ([`Purpose::Import`]), and the setting is left out otherwise. A reference
//! that can't be resolved isn't an error: it is listed ([`PluginConfig::unresolved`]), so that
//! only the import that needs it fails. The `config` of an environment is the exception
//! ([`Purpose::Environment`]): it has no place in the secret store yet, so its references are
//! resolved at every start, and one that can't be resolved is an error.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use serde_json::{Map, Number, Value};

use super::error::{ConfigError, KeyPath, Segment};
use super::legacy::{Purpose, Reference, Resolver};
use super::secrets::{REDACTED, Secret, scrub};

/// A reference in a `config` table that has no value: it can't be resolved, or nothing reads
/// references there. The setting is left out of the config.
///
/// Displayed as `<key>: <reason>`, naming the secret or variable and never a value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnresolvedReference {
    /// The setting in `doozers.toml`, in full: `provider.anthropic.config.api_key`.
    pub key: KeyPath,
    /// Why there is no value.
    pub reason: String,
}

impl fmt::Display for UnresolvedReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.key, self.reason)
    }
}

/// An instance's `config` table as JSON, with every `{ secret = ... }` and `{ env = ... }`
/// reference that could be resolved replaced by its value.
///
/// The paths that held references are remembered: `Debug` and [`PluginConfig::redacted`] show
/// `<redacted>` there. Only [`PluginConfig::to_json`], for `Configure`, has the values.
#[derive(Clone, PartialEq, Default)]
pub struct PluginConfig {
    value: Map<String, Value>,
    secret_paths: BTreeSet<KeyPath>,
    /// The values the references resolved to.
    secrets: Vec<Secret>,
    /// The references that have no value.
    unresolved: Vec<UnresolvedReference>,
}

impl PluginConfig {
    /// Converts the `config` value at `path` in `file`. A reference is resolved if `purpose` is
    /// an import, and left out of the config if it can't be or isn't.
    pub(crate) fn from_toml(
        file: &Path,
        path: &KeyPath,
        value: Option<toml::Value>,
        resolver: &Resolver<'_>,
        purpose: Purpose,
    ) -> Result<Self, ConfigError> {
        let table = match value {
            None => toml::Table::new(),
            Some(toml::Value::Table(table)) => table,
            Some(other) => {
                return Err(ConfigError::at(
                    file,
                    path.clone(),
                    format!("must be a table, not {}", other.type_str()),
                ));
            }
        };
        let mut converter = Converter {
            file,
            root: path,
            resolver,
            purpose,
            secret_paths: BTreeSet::new(),
            secrets: Vec::new(),
            unresolved: Vec::new(),
        };
        let value = converter.table(&KeyPath::root(), table)?;
        Ok(Self {
            value,
            secret_paths: converter.secret_paths,
            secrets: converter.secrets,
            unresolved: converter.unresolved,
        })
    }

    /// A config from `settings`, a JSON object with its secret values in place, whose values at
    /// `secret_paths` are secrets (an instance stored in the database: its secret fields come
    /// from the secret store). Anything that isn't an object is an empty config.
    pub fn from_settings(settings: Value, secret_paths: BTreeSet<KeyPath>) -> Self {
        let Value::Object(value) = settings else {
            return Self::default();
        };
        let root = Value::Object(value);
        let secrets = secret_paths
            .iter()
            .filter_map(|path| {
                path.segments()
                    .iter()
                    .try_fold(&root, |value, segment| match segment {
                        Segment::Key(key) => value.get(key.as_str()),
                        Segment::Index(index) => value.get(*index),
                    })
            })
            .filter_map(Value::as_str)
            .map(Secret::new)
            .collect();
        let Value::Object(value) = root else {
            unreachable!("built from an object")
        };
        Self {
            value,
            secret_paths,
            secrets,
            unresolved: Vec::new(),
        }
    }

    /// The table as a JSON object with secret values in place, for `Configure` only.
    pub fn to_json(&self) -> Value {
        Value::Object(self.value.clone())
    }

    /// The table as a JSON object with `"<redacted>"` at every secret path, safe to log or show.
    pub fn redacted(&self) -> Value {
        let mut value = Value::Object(self.value.clone());
        for path in &self.secret_paths {
            if let Some(slot) = lookup_mut(&mut value, path) {
                *slot = Value::String(REDACTED.to_owned());
            }
        }
        value
    }

    /// The paths, relative to the `config` table, whose values came from references.
    pub fn secret_paths(&self) -> impl Iterator<Item = &KeyPath> {
        self.secret_paths.iter()
    }

    /// The values that came from references, for scrubbing other text ([`scrub`]).
    pub fn secrets(&self) -> impl Iterator<Item = &Secret> {
        self.secrets.iter()
    }

    /// The references that have no value, in the order the table has them.
    pub fn unresolved(&self) -> &[UnresolvedReference] {
        &self.unresolved
    }

    /// `message` with this config's secret values replaced by `<redacted>` ([`scrub`]): for text
    /// the component built from its config, such as a `Configure` validation error, before it is
    /// logged or shown.
    pub fn scrub(&self, message: &str) -> String {
        scrub(message, &self.secrets.iter().collect::<Vec<_>>())
    }
}

impl fmt::Debug for PluginConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PluginConfig({})", self.redacted())
    }
}

fn lookup_mut<'v>(value: &'v mut Value, path: &KeyPath) -> Option<&'v mut Value> {
    path.segments()
        .iter()
        .try_fold(value, |value, segment| match segment {
            Segment::Key(key) => value.get_mut(key.as_str()),
            Segment::Index(index) => value.get_mut(*index),
        })
}

struct Converter<'a> {
    file: &'a Path,
    /// The path of the `config` table in the file.
    root: &'a KeyPath,
    resolver: &'a Resolver<'a>,
    purpose: Purpose,
    secret_paths: BTreeSet<KeyPath>,
    secrets: Vec<Secret>,
    unresolved: Vec<UnresolvedReference>,
}

impl Converter<'_> {
    fn err(&self, path: &KeyPath, reason: impl Into<String>) -> ConfigError {
        ConfigError::at(self.file, self.root.join(path), reason)
    }

    /// A table's entries, leaving out those that are references without a value.
    fn table(
        &mut self,
        path: &KeyPath,
        table: toml::Table,
    ) -> Result<Map<String, Value>, ConfigError> {
        let mut map = Map::new();
        for (key, value) in table {
            if let Some(value) = self.value(&path.key(&key), value)? {
                map.insert(key, value);
            }
        }
        Ok(map)
    }

    /// Converts one TOML value. A reference becomes its value, or `None` if it has none (listed
    /// in `unresolved`); datetimes become their TOML text (RFC 3339 for offset datetimes);
    /// infinite and NaN floats, which JSON can't represent, are errors.
    fn value(&mut self, path: &KeyPath, value: toml::Value) -> Result<Option<Value>, ConfigError> {
        match Reference::of(&value) {
            Some(Ok(reference)) => {
                let key = self.root.join(path);
                return Ok(
                    match self
                        .resolver
                        .resolve(self.file, &key, reference, self.purpose)
                    {
                        Ok(secret) => {
                            self.secret_paths.insert(path.clone());
                            let value = Value::String(secret.expose().to_owned());
                            self.secrets.push(secret);
                            Some(value)
                        }
                        Err(error) if self.purpose == Purpose::Environment => return Err(error),
                        Err(error) => {
                            self.unresolved.push(UnresolvedReference {
                                key,
                                reason: error.reason,
                            });
                            None
                        }
                    },
                );
            }
            Some(Err(reason)) if self.purpose == Purpose::Environment => {
                return Err(self.err(path, reason));
            }
            Some(Err(reason)) => {
                self.unresolved.push(UnresolvedReference {
                    key: self.root.join(path),
                    reason,
                });
                return Ok(None);
            }
            None => {}
        }
        Ok(Some(match value {
            toml::Value::String(s) => Value::String(s),
            toml::Value::Integer(i) => Value::Number(i.into()),
            toml::Value::Float(f) => {
                Value::Number(Number::from_f64(f).ok_or_else(|| {
                    self.err(path, "infinite and NaN floats can't be sent as JSON")
                })?)
            }
            toml::Value::Boolean(b) => Value::Bool(b),
            toml::Value::Datetime(d) => Value::String(d.to_string()),
            // A reference without a value is `null` here, so that the items after it keep their
            // indexes, which the paths of `unresolved` and `secret_paths` name.
            toml::Value::Array(items) => Value::Array(
                items
                    .into_iter()
                    .enumerate()
                    .map(|(i, item)| Ok(self.value(&path.index(i), item)?.unwrap_or(Value::Null)))
                    .collect::<Result<_, ConfigError>>()?,
            ),
            toml::Value::Table(table) => Value::Object(self.table(path, table)?),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use serde_json::json;

    use super::super::legacy::LegacySecrets;
    use super::*;

    fn convert_for(src: &str, purpose: Purpose) -> Result<PluginConfig, ConfigError> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("secrets.toml"),
            "anthropic = \"sk-ant-secret\"\n",
        )
        .unwrap();
        let secrets = LegacySecrets::new(dir.path().join("secrets.toml"));
        let env = |name: &str| (name == "TOKEN").then(|| OsString::from("env-secret"));
        let resolver = Resolver::new(&secrets, &env);
        let table: toml::Table = toml::from_str(src).unwrap();
        let path = KeyPath::root().key("channel").key("irc").key("config");
        PluginConfig::from_toml(
            Path::new("doozers.toml"),
            &path,
            Some(toml::Value::Table(table)),
            &resolver,
            purpose,
        )
    }

    fn convert(src: &str) -> Result<PluginConfig, ConfigError> {
        convert_for(src, Purpose::Import)
    }

    #[test]
    fn toml_converts_to_json() {
        let json = convert(
            r##"
            server = "irc.libera.chat:6697"
            port = 6697
            ratio = 0.5
            tls = true
            channels = ["#giles", "#rust"]
            since = 1979-05-27T07:32:00Z
            day = 1979-05-27
            nested = { deep = [{ x = 1 }] }
            "##,
        )
        .unwrap()
        .to_json();
        assert_eq!(
            json,
            json!({
                "server": "irc.libera.chat:6697",
                "port": 6697,
                "ratio": 0.5,
                "tls": true,
                "channels": ["#giles", "#rust"],
                "since": "1979-05-27T07:32:00Z",
                "day": "1979-05-27",
                "nested": { "deep": [{ "x": 1 }] },
            })
        );
        assert_eq!(convert("").unwrap().to_json(), json!({}));
    }

    #[test]
    fn non_finite_floats_are_errors_at_their_path() {
        let err = convert("a = { b = [1.0, inf] }").unwrap_err();
        assert_eq!(err.key.to_string(), "channel.irc.config.a.b[1]");
        assert!(err.reason.contains("NaN"), "{err}");
        assert!(convert("x = nan").is_err());
    }

    #[test]
    fn references_resolve_for_an_import_and_are_redacted() {
        let config = convert(
            r#"
            api_key = { secret = "anthropic" }
            servers = [{ password = { env = "TOKEN" } }, { password = "plain" }]
            not_a_ref = { secret = "anthropic", note = "two keys" }
            "#,
        )
        .unwrap();
        assert_eq!(
            config.to_json(),
            json!({
                "api_key": "sk-ant-secret",
                "servers": [{ "password": "env-secret" }, { "password": "plain" }],
                "not_a_ref": { "secret": "anthropic", "note": "two keys" },
            })
        );
        let redacted = json!({
            "api_key": "<redacted>",
            "servers": [{ "password": "<redacted>" }, { "password": "plain" }],
            "not_a_ref": { "secret": "anthropic", "note": "two keys" },
        });
        assert_eq!(config.redacted(), redacted);
        let paths: Vec<String> = config.secret_paths().map(ToString::to_string).collect();
        assert_eq!(paths, ["api_key", "servers[0].password"]);
        assert!(config.unresolved().is_empty());

        let debug = format!("{config:?}");
        assert!(!debug.contains("sk-ant-secret"), "{debug}");
        assert!(!debug.contains("env-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn references_are_left_out_where_nothing_reads_them() {
        let config = convert_for(
            r#"
            api_key = { secret = "anthropic" }
            servers = [{ env = "TOKEN" }, "plain"]
            kept = 1
            "#,
            Purpose::Ignored,
        )
        .unwrap();
        assert_eq!(
            config.to_json(),
            json!({ "servers": [null, "plain"], "kept": 1 })
        );
        assert_eq!(config.secret_paths().count(), 0);
        let keys: Vec<String> = config
            .unresolved()
            .iter()
            .map(|u| u.key.to_string())
            .collect();
        assert_eq!(
            keys,
            [
                "channel.irc.config.api_key",
                "channel.irc.config.servers[0]"
            ]
        );
        assert!(config.unresolved()[0].reason.contains("no longer read"));
        // No value in the message or the debug output.
        let shown = format!("{} {config:?}", config.unresolved()[0]);
        assert!(!shown.contains("sk-ant-secret"), "{shown}");
    }

    #[test]
    fn scrub_removes_secret_values_from_messages() {
        let config = convert(
            r#"
            api_key = { secret = "anthropic" }
            short = { env = "TOKEN" }
            plain = "sk-ant"
            "#,
        )
        .unwrap();
        let message = "api_key sk-ant-secret rejected; token env-secret; prefix sk-ant";
        assert_eq!(
            config.scrub(message),
            "api_key <redacted> rejected; token <redacted>; prefix sk-ant"
        );
        assert_eq!(convert("").unwrap().scrub("nothing"), "nothing");
        let secrets: Vec<&str> = config.secrets().map(Secret::expose).collect();
        assert_eq!(secrets, ["sk-ant-secret", "env-secret"]);
    }

    #[test]
    fn bad_references_are_listed_at_their_path_not_errors() {
        let cases = [
            (
                "a = { secret = \"missing\" }",
                "channel.irc.config.a",
                "no secret \"missing\"",
            ),
            (
                "a = [{ env = \"UNSET\" }]",
                "channel.irc.config.a[0]",
                "UNSET is not set",
            ),
            (
                "a = { b = { secret = 5 } }",
                "channel.irc.config.a.b",
                "non-empty string",
            ),
        ];
        for (src, key, reason) in cases {
            let config = convert(src).unwrap();
            let [unresolved] = config.unresolved() else {
                panic!("{src}: {:?}", config.unresolved());
            };
            assert_eq!(unresolved.key.to_string(), key, "{unresolved}");
            assert!(unresolved.reason.contains(reason), "{unresolved}");
        }
    }
}
