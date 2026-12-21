//! What is left of `secrets.toml` and of the `{ secret = "name" }` and `{ env = "NAME" }`
//! references of `doozers.toml` (PLAN section 7.7).
//!
//! Every credential is in the secret store now, and is set in the web UI. An install from before
//! that has its credentials in `secrets.toml` and in the environment, which the references
//! named, so the one-time imports of the tables (providers, channels, stdio toolsets, remote
//! plugins' `auth`, the web channel's proxy secret) resolve them to move each value into the
//! store. A channel's table is read at every start until its plugin has answered `Describe` and
//! the import has completed. An environment's `config` has no place in the store yet, so its
//! references are resolved at every start ([`Purpose::Environment`]). Nothing else reads them: a
//! reference anywhere else, or in a table whose import has run, is ignored, and so is
//! `secrets.toml` itself. `serve` logs a warning for each reference ([`LegacyReference`]) and for
//! the file ([`secrets_file_warning`]), at every start, until they are removed.
//!
//! A reference that can't be resolved is never an error while loading, except in an environment's
//! `config`: only an import that needs it fails, and says so
//! ([`PluginConfig::unresolved`](super::PluginConfig::unresolved)). Errors name the key path and
//! the secret or variable, never a value.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::error::{ConfigError, KeyPath, Position, locate};
use super::names::InstanceName;
use super::secrets::Secret;

/// What `{ secret = "name" }` references resolve against: the contents of `secrets.toml`, a flat
/// table of names to strings. The file is read the first time a reference needs it, and never if
/// none does. Any problem with it is the reason a reference can't be resolved: it isn't an error.
#[derive(Debug)]
pub struct LegacySecrets {
    file: PathBuf,
    loaded: OnceLock<Result<BTreeMap<String, Option<Secret>>, String>>,
}

impl LegacySecrets {
    /// The secrets of `file`, which needn't exist.
    pub fn new(file: impl Into<PathBuf>) -> Self {
        Self {
            file: file.into(),
            loaded: OnceLock::new(),
        }
    }

    /// The value named `name`.
    ///
    /// # Errors
    ///
    /// Why there isn't one: no such file, a file that can't be read, or no such name. Never quotes
    /// a value.
    pub fn get(&self, name: &str) -> Result<&Secret, String> {
        let values = self
            .loaded
            .get_or_init(|| read(&self.file))
            .as_ref()
            .map_err(Clone::clone)?;
        match values.get(name) {
            Some(Some(secret)) => Ok(secret),
            Some(None) => Err(format!(
                "secret {name:?} in {} isn't a string",
                self.file.display()
            )),
            None if self.file.exists() => {
                Err(format!("no secret {name:?} in {}", self.file.display()))
            }
            None => Err(format!(
                "no secret {name:?}: {} does not exist",
                self.file.display()
            )),
        }
    }
}

/// Reads `file`: a flat table, whose values that aren't strings are `None`. A file that doesn't
/// exist is an empty table. The reason it can't be read never quotes the file's contents.
fn read(file: &Path) -> Result<BTreeMap<String, Option<Secret>>, String> {
    let source = match fs::read_to_string(file) {
        Ok(source) => source,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(format!("cannot read {}: {error}", file.display())),
    };
    let table: toml::Table = toml::from_str(&source)
        .map_err(|error| format!("{} isn't valid TOML: {}", file.display(), error.message()))?;
    Ok(table
        .into_iter()
        .map(|(name, value)| match value {
            toml::Value::String(value) => (name, Some(Secret::new(value))),
            _ => (name, None),
        })
        .collect())
}

/// A `{ secret = "name" }` or `{ env = "NAME" }` reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reference<'a> {
    /// A name in `secrets.toml`.
    Secret(&'a str),
    /// An environment variable of the `doozers` process.
    Env(&'a str),
}

impl<'a> Reference<'a> {
    /// Whether `value` is a reference: an inline table with exactly one key, `secret` or `env`.
    /// `Some(Err(reason))` if it has that shape but doesn't name a secret or variable.
    pub(crate) fn of(value: &'a toml::Value) -> Option<Result<Self, String>> {
        let table = value.as_table()?;
        if table.len() != 1 {
            return None;
        }
        let (key, name) = table.iter().next()?;
        let reference: fn(&'a str) -> Self = match key.as_str() {
            "secret" => Self::Secret,
            "env" => Self::Env,
            _ => return None,
        };
        Some(match name.as_str() {
            Some(name) if !name.is_empty() => Ok(reference(name)),
            _ => Err(format!(
                "`{{ {key} = ... }}` must name a {} as a non-empty string",
                if key == "secret" {
                    "secret"
                } else {
                    "variable"
                }
            )),
        })
    }
}

/// What Doozers does with a reference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// The first start imports its value into the secret store, if the table that has it hasn't
    /// been imported yet. After that the reference is ignored.
    Import,
    /// An environment's `config`, which has no place in the secret store yet (issue #238): the
    /// reference is resolved at every start, and one that can't be resolved is an error.
    Environment,
    /// Nothing reads it: the setting that has it is left out.
    Ignored,
}

/// A `{ secret = "name" }` or `{ env = "NAME" }` reference that `doozers.toml` still has. It is
/// ignored, except for the one-time import of the table that has it.
///
/// Displayed as a warning naming the key and the secret or variable, never a value.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LegacyReference {
    /// The file with the key.
    pub file: PathBuf,
    /// Where in the file, if known.
    pub position: Option<Position>,
    /// The key that has the reference, in full: `provider.anthropic.config.api_key`.
    pub key: KeyPath,
    /// What the reference names.
    pub names: ReferenceName,
    /// What Doozers does with it.
    pub purpose: Purpose,
}

/// What a reference names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReferenceName {
    /// A secret of `secrets.toml`.
    Secret(String),
    /// An environment variable.
    Env(String),
}

impl LegacyReference {
    /// Where the key is in its file, for listing in file order. Keys without a position come
    /// first.
    pub(crate) fn order(&self) -> Option<(usize, usize)> {
        self.position.map(|p| (p.line, p.column))
    }

    /// Whether Doozers still reads the reference: always for an environment's `config`, and for
    /// a channel's table while its instance is one of `awaiting_import`.
    pub fn in_use(&self, awaiting_import: &[InstanceName]) -> bool {
        match self.purpose {
            Purpose::Environment => true,
            Purpose::Ignored => false,
            Purpose::Import => awaiting_import.iter().any(|name| {
                self.key
                    .starts_with(&KeyPath::root().key("channel").key(name.as_str()))
            }),
        }
    }

    /// The warning for this reference, given the channel instances that still await the import
    /// of their table's `config`.
    pub fn warning(&self, awaiting_import: &[InstanceName]) -> String {
        self.describe(self.in_use(awaiting_import))
    }

    fn describe(&self, in_use: bool) -> String {
        let name = match &self.names {
            ReferenceName::Secret(name) => format!("{{ secret = {name:?} }}"),
            ReferenceName::Env(name) => format!("{{ env = {name:?} }}"),
        };
        let mut text = format!("{}", self.file.display());
        if let Some(Position { line, column }) = self.position {
            text.push_str(&format!(":{line}:{column}"));
        }
        text.push_str(&format!(
            ": `{}` is the reference {name}, which Doozers ",
            self.key
        ));
        text.push_str(match (self.purpose, in_use) {
            (Purpose::Environment, _) => {
                "still reads at every start, because the settings of an environment aren't in the \
                 secret store yet. Keep it. The setting will move to the secret store (issue #238)"
            }
            (Purpose::Import, true) => {
                "still reads, because the settings of this channel haven't been imported yet. \
                 Keep it until a later start says it can be removed"
            }
            (Purpose::Import, false) => {
                "reads only to import its value into the secret store the first time it starts, \
                 and ignores after that. Remove it, and set the value in the web UI"
            }
            (Purpose::Ignored, _) => {
                "no longer reads, so the setting is left out. Write the value in doozers.toml \
                 instead, or declare it as a field of the plugin if it is a secret"
            }
        });
        text
    }
}

impl fmt::Display for LegacyReference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.describe(false))
    }
}

/// The warning for the leftover `secrets.toml` at `file`, given the `references` that
/// `doozers.toml` still has and the channel instances that still await the import of their
/// table's `config`. Doozers advises deleting the file only once nothing reads it.
pub fn secrets_file_warning(
    file: &Path,
    references: &[LegacyReference],
    awaiting_import: &[InstanceName],
) -> String {
    let environments = references.iter().any(|reference| {
        matches!(reference.names, ReferenceName::Secret(_))
            && reference.purpose == Purpose::Environment
    });
    match (awaiting_import.is_empty(), environments) {
        (false, _) => format!(
            "{} is still read, because the settings of a channel haven't been imported yet. \
             Keep it",
            file.display()
        ),
        (true, true) => format!(
            "{} is still read for the settings of environments, which aren't in the secret store \
             yet (issue #238). Keep it",
            file.display()
        ),
        (true, false) => format!(
            "{} is no longer read, except to import the secrets that doozers.toml refers to the \
             first time Doozers starts. Credentials are in the secret store and set in the web \
             UI. Keep the file until you have checked that everything works, then delete it",
            file.display()
        ),
    }
}

/// Resolves references for one load, and remembers every one it meets.
pub(crate) struct Resolver<'a> {
    pub secrets: &'a LegacySecrets,
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// The references met so far: key, name, and purpose, resolved or not.
    pub seen: RefCell<Vec<(KeyPath, ReferenceName, Purpose)>>,
}

impl<'a> Resolver<'a> {
    pub(crate) fn new(
        secrets: &'a LegacySecrets,
        env: &'a dyn Fn(&str) -> Option<OsString>,
    ) -> Self {
        Self {
            secrets,
            env,
            seen: RefCell::default(),
        }
    }

    /// What the references met are, as [`LegacyReference`]s of `file`, whose contents are
    /// `source`, in file order.
    pub(crate) fn references(&self, file: &Path, source: &str) -> Vec<LegacyReference> {
        let mut references: Vec<LegacyReference> = self
            .seen
            .borrow()
            .iter()
            .map(|(key, names, purpose)| LegacyReference {
                file: file.to_path_buf(),
                position: locate(source, key),
                key: key.clone(),
                names: names.clone(),
                purpose: *purpose,
            })
            .collect();
        references.sort_by_key(LegacyReference::order);
        references
    }

    /// Resolves `reference`, found at `path` in `file`, if `purpose` isn't [`Purpose::Ignored`].
    /// The reference is remembered either way.
    pub(crate) fn resolve(
        &self,
        file: &Path,
        path: &KeyPath,
        reference: Reference<'_>,
        purpose: Purpose,
    ) -> Result<Secret, ConfigError> {
        let err = |reason: String| ConfigError::at(file, path.clone(), reason);
        let names = match reference {
            Reference::Secret(name) => ReferenceName::Secret(name.to_owned()),
            Reference::Env(name) => ReferenceName::Env(name.to_owned()),
        };
        self.seen.borrow_mut().push((path.clone(), names, purpose));
        if purpose == Purpose::Ignored {
            return Err(err(
                "references to secrets.toml and the environment are no longer read here".to_owned(),
            ));
        }
        match reference {
            Reference::Secret(name) => self.secrets.get(name).cloned().map_err(err),
            Reference::Env(name) => match (self.env)(name) {
                Some(value) => value
                    .into_string()
                    .map(Secret::new)
                    .map_err(|_| err(format!("environment variable {name} is not valid UTF-8"))),
                None => Err(err(format!("environment variable {name} is not set"))),
            },
        }
    }

    /// A credential value: a string, or a reference to one.
    pub(crate) fn value(
        &self,
        file: &Path,
        path: &KeyPath,
        value: &toml::Value,
        purpose: Purpose,
    ) -> Result<Secret, ConfigError> {
        match Reference::of(value) {
            Some(Ok(reference)) => self.resolve(file, path, reference, purpose),
            Some(Err(reason)) => Err(ConfigError::at(file, path.clone(), reason)),
            None => match value {
                toml::Value::String(s) => Ok(Secret::new(s.as_str())),
                other => Err(ConfigError::at(
                    file,
                    path.clone(),
                    format!("must be a string, not {}", other.type_str()),
                )),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secrets_file(contents: &str) -> (tempfile::TempDir, LegacySecrets) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secrets.toml");
        fs::write(&file, contents).unwrap();
        (dir, LegacySecrets::new(file))
    }

    #[test]
    fn a_secrets_file_is_read_whatever_its_mode_and_never_when_nothing_asks() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, secrets) = secrets_file("a = \"x\"\nn = 5\n");
        fs::set_permissions(&secrets.file, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(secrets.get("a").unwrap().expose(), "x");
        assert!(secrets.get("n").unwrap_err().contains("isn't a string"));
        assert!(secrets.get("b").unwrap_err().contains("no secret \"b\""));

        // Nothing is read until a reference asks: a file that is a directory is only a reason.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("secrets.toml");
        fs::create_dir(&file).unwrap();
        let secrets = LegacySecrets::new(&file);
        let reason = secrets.get("a").unwrap_err();
        assert!(reason.contains("cannot read"), "{reason}");
    }

    #[test]
    fn a_missing_secrets_file_is_a_reason_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = LegacySecrets::new(dir.path().join("secrets.toml"));
        let reason = secrets.get("a").unwrap_err();
        assert!(reason.contains("does not exist"), "{reason}");
    }

    #[test]
    fn a_problem_with_the_secrets_file_never_shows_a_value() {
        for contents in [
            "token = \"hunter2-12345678\n",
            "token = 'hunter2-12345678\n",
            "token = hunter2-12345678\n",
            "hunter2 = \"a\"\nhunter2 = \"12345678\"\n",
        ] {
            let (_dir, secrets) = secrets_file(contents);
            let reason = secrets.get("token").unwrap_err();
            assert!(reason.contains("isn't valid TOML"), "{reason}");
            assert!(!reason.contains("12345678"), "{reason}");
        }
        let (_dir, secrets) = secrets_file("token = { v = \"hunter2-12345678\" }\n");
        let reason = secrets.get("token").unwrap_err();
        assert!(!reason.contains("12345678"), "{reason}");
    }

    #[test]
    fn references() {
        let t =
            |src: &str| -> toml::Value { toml::from_str::<toml::Table>(src).unwrap()["v"].clone() };
        let secret = t("v = { secret = \"github\" }");
        assert_eq!(
            Reference::of(&secret),
            Some(Ok(Reference::Secret("github")))
        );
        let env = t("v = { env = \"GITHUB_TOKEN\" }");
        assert_eq!(
            Reference::of(&env),
            Some(Ok(Reference::Env("GITHUB_TOKEN")))
        );
        for not_a_reference in [
            "v = \"plain\"",
            "v = {}",
            "v = { secret = \"a\", other = 1 }",
            "v = { secrets = \"a\" }",
            "v = [{ secret = \"a\" }]",
        ] {
            assert_eq!(
                Reference::of(&t(not_a_reference)),
                None,
                "{not_a_reference}"
            );
        }
        for bad in [
            "v = { secret = 1 }",
            "v = { env = \"\" }",
            "v = { env = [\"A\"] }",
        ] {
            let err = Reference::of(&t(bad)).unwrap().unwrap_err();
            assert!(err.contains("non-empty string"), "{bad}: {err}");
        }
    }

    #[test]
    fn an_import_resolves_and_anything_else_is_ignored() {
        let (_dir, secrets) = secrets_file("github = \"ghp-secret\"\n");
        let env = |name: &str| match name {
            "TOKEN" => Some(OsString::from("env-secret")),
            "BINARY" => Some(std::os::unix::ffi::OsStringExt::from_vec(vec![0xff])),
            _ => None,
        };
        let resolver = Resolver::new(&secrets, &env);
        let file = Path::new("/h/doozers.toml");
        let path = KeyPath::root().key("x");
        let resolve = |r, purpose| resolver.resolve(file, &path, r, purpose);
        assert_eq!(
            resolve(Reference::Secret("github"), Purpose::Import)
                .unwrap()
                .expose(),
            "ghp-secret"
        );
        assert_eq!(
            resolve(Reference::Env("TOKEN"), Purpose::Import)
                .unwrap()
                .expose(),
            "env-secret"
        );

        let err = resolve(Reference::Secret("gitlab"), Purpose::Import).unwrap_err();
        assert_eq!(err.key, path);
        assert!(err.reason.contains("no secret \"gitlab\" in"), "{err}");
        let err = resolve(Reference::Env("UNSET"), Purpose::Import).unwrap_err();
        assert!(err.reason.contains("UNSET is not set"), "{err}");
        let err = resolve(Reference::Env("BINARY"), Purpose::Import).unwrap_err();
        assert!(err.reason.contains("not valid UTF-8"), "{err}");

        // Ignored: resolvable, but never resolved.
        let err = resolve(Reference::Secret("github"), Purpose::Ignored).unwrap_err();
        assert!(err.reason.contains("no longer read"), "{err}");
        assert_eq!(resolver.seen.borrow().len(), 6);
    }

    #[test]
    fn credential_values() {
        let (_dir, secrets) = secrets_file("s = \"from-file\"\n");
        let resolver = Resolver::new(&secrets, &|_| None);
        let file = Path::new("/h/doozers.toml");
        let path = KeyPath::root().key("auth").key("bearer");
        let value = |src: &str| {
            let v = toml::from_str::<toml::Table>(src).unwrap()["v"].clone();
            resolver.value(file, &path, &v, Purpose::Import)
        };
        assert_eq!(value("v = \"literal\"").unwrap().expose(), "literal");
        assert_eq!(
            value("v = { secret = \"s\" }").unwrap().expose(),
            "from-file"
        );
        let err = value("v = 123456789").unwrap_err();
        assert!(err.reason.contains("not integer"), "{err}");
        assert!(!err.to_string().contains("123456789"), "{err}");
        let err = value("v = { secret = \"s\", x = 1 }").unwrap_err();
        assert!(err.reason.contains("not table"), "{err}");
    }

    #[test]
    fn the_warning_names_the_key_and_what_it_refers_to() {
        let source = "[provider.anthropic]\nconfig = { api_key = { secret = \"a\" } }\n";
        let (_dir, secrets) = secrets_file("");
        let resolver = Resolver::new(&secrets, &|_| None);
        let file = Path::new("/h/doozers.toml");
        let key = KeyPath::root()
            .key("provider")
            .key("anthropic")
            .key("config")
            .key("api_key");
        let _ = resolver.resolve(file, &key, Reference::Secret("a"), Purpose::Import);
        let _ = resolver.resolve(file, &key, Reference::Env("A"), Purpose::Ignored);
        let found = resolver.references(file, source);
        let texts: Vec<String> = found.iter().map(ToString::to_string).collect();
        assert!(
            texts[0].starts_with("/h/doozers.toml:2:12: `provider.anthropic.config.api_key` is the reference { secret = \"a\" }"),
            "{texts:?}"
        );
        assert!(texts[0].contains("only to import"), "{texts:?}");
        assert!(texts[1].contains("{ env = \"A\" }"), "{texts:?}");
        assert!(texts[1].contains("no longer reads"), "{texts:?}");
    }

    /// The references a channel's table, an environment's, and a provider's have, resolved.
    fn sample_references() -> Vec<LegacyReference> {
        let source = "[channel.irc]\nconfig = { password = { secret = \"irc\" } }\n\
                      [environment.box]\nconfig = { password = { secret = \"box\" } }\n\
                      [provider.anthropic]\nconfig = { api_key = { secret = \"a\" } }\n";
        let (_dir, secrets) = secrets_file("irc = \"x\"\nbox = \"y\"\na = \"z\"\n");
        let resolver = Resolver::new(&secrets, &|_| None);
        let file = Path::new("/h/doozers.toml");
        let at = |kind: &str, name: &str| {
            KeyPath::root()
                .key(kind)
                .key(name)
                .key("config")
                .key(if kind == "provider" {
                    "api_key"
                } else {
                    "password"
                })
        };
        let resolve = |kind, name, secret, purpose| {
            resolver
                .resolve(file, &at(kind, name), Reference::Secret(secret), purpose)
                .unwrap()
        };
        resolve("channel", "irc", "irc", Purpose::Import);
        // An environment's `config` is read at every start, like an import.
        assert_eq!(
            resolve("environment", "box", "box", Purpose::Environment).expose(),
            "y"
        );
        resolve("provider", "anthropic", "a", Purpose::Import);
        resolver.references(file, source)
    }

    #[test]
    fn a_reference_of_a_channel_that_awaits_its_import_is_still_in_use() {
        let found = sample_references();
        let irc = InstanceName::new("irc").unwrap();
        let in_use = |awaiting: &[InstanceName]| -> Vec<bool> {
            found.iter().map(|r| r.in_use(awaiting)).collect()
        };
        // The environment's reference is read whatever else is true; nothing else is, unless its
        // channel awaits.
        assert_eq!(in_use(&[]), [false, true, false]);
        assert_eq!(in_use(std::slice::from_ref(&irc)), [true, true, false]);
        // A channel that awaits doesn't make another's table in use.
        assert_eq!(
            in_use(&[InstanceName::new("libera").unwrap()]),
            [false, true, false]
        );

        let waiting = found[0].warning(&[irc]);
        assert!(waiting.contains("still reads"), "{waiting}");
        assert!(waiting.contains("Keep it"), "{waiting}");
        assert!(!waiting.contains("Remove it"), "{waiting}");
        let done = found[0].warning(&[]);
        assert!(done.contains("Remove it"), "{done}");
        // An environment's reference is kept, with where the setting is going.
        let environment = found[1].warning(&[]);
        assert!(environment.contains("still reads"), "{environment}");
        assert!(environment.contains("#238"), "{environment}");
        assert!(!environment.contains("Remove it"), "{environment}");
        assert_eq!(found[2].warning(&[]), found[2].to_string());
    }

    #[test]
    fn secrets_toml_is_advised_for_deletion_only_when_nothing_reads_it() {
        let file = Path::new("/h/secrets.toml");
        let found = sample_references();
        let imports = [found[0].clone(), found[2].clone()];
        let delete = |references: &[LegacyReference], awaiting: &[InstanceName]| {
            secrets_file_warning(file, references, awaiting).contains("then delete it")
        };
        assert!(delete(&imports, &[]));
        assert!(delete(&[], &[]));
        // A channel that still awaits its import needs it, whether or not the reference it
        // resolves is from the file.
        let awaiting = [InstanceName::new("irc").unwrap()];
        assert!(!delete(&imports, &awaiting));
        assert!(!delete(&[], &awaiting));
        assert!(secrets_file_warning(file, &imports, &awaiting).contains("Keep it"));
        // So does an environment that names a secret in it.
        assert!(!delete(&found, &[]));
        let message = secrets_file_warning(file, &found, &[]);
        assert!(message.contains("environments"), "{message}");
        assert!(message.contains("Keep it"), "{message}");
    }
}
