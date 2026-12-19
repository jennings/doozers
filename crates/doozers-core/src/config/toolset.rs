//! Validating one toolset against the rest of the configuration, whatever its source: a
//! `[toolset.<name>]` table of `doozers.toml` or a [`ToolsetSpec`] parsed from JSON (PLAN section
//! 7.10).
//!
//! [`validate_toolset`] runs the per-toolset rules of instance validation (`Ctx::toolset`) and
//! the checks that involve other instances: `name_clash` and `check_binary_dirs`. Loading
//! `doozers.toml` calls the same three, with every instance at once, so both sources follow the
//! same rules.

use std::cell::RefCell;
use std::fmt;
use std::path::Path;

use doozers_types::Kind;

use super::discovery::{discover_plugin, find_program};
use super::error::{ConfigError, KeyPath};
use super::instances::{
    ChannelInstance, ChannelRuntime, Ctx, EnvironmentInstance, EnvironmentRuntime, Sandbox,
    ToolsetInstance, ToolsetSpec, ToolsetTransport,
};
use super::names::InstanceName;
use super::sandbox::{self, BinaryDirs};
use super::secrets::{Resolver, Secrets};
use super::{Config, LoadOptions};
use crate::paths::DataRoot;

/// What [`validate_toolset`] needs besides the spec.
#[derive(Clone, Copy)]
pub struct ToolsetContext<'a> {
    /// The data root: toolset data directories, `<root>/plugins/`, and the socket directory
    /// (`DataRoot::socket_dir`) that no grant may overlap.
    pub root: &'a DataRoot,
    /// The secrets that `{ secret = "name" }` references resolve against.
    pub secrets: &'a Secrets,
    /// The built-in components, the environment (for `{ env = "NAME" }` references and the `PATH`
    /// that commands and plugin binaries are found on), and the running `doozers` binary.
    pub options: &'a LoadOptions<'a>,
    /// The running configuration: the other instances the toolset must not clash with.
    pub config: &'a Config,
    /// The toolset of `config` that the validated one replaces, if any: `None` to add a toolset,
    /// its own name to edit it, its old name to rename it. Only this instance is left out of the
    /// name check and of the other instances' grants and directories.
    pub replacing: Option<&'a InstanceName>,
}

/// A toolset that can't be used, and why.
///
/// Displayed as `<key>: <reason>`, or just the reason when `key` is the root.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ToolsetError {
    /// The key of the spec with the problem, as its table writes it (`env.TOKEN`,
    /// `sandbox.write[0]`), so a form can show the reason next to the field. The root if the
    /// problem is with the toolset as a whole: its name, or what it conflicts with.
    pub key: KeyPath,
    /// What is wrong. Never contains a secret value.
    pub reason: String,
}

impl ToolsetError {
    /// `error`, which `Ctx` or [`check_binary_dirs`] raised for the toolset whose table is `own`
    /// (`toolset.<name>`). A problem at another instance's key (its grant overlaps this toolset's
    /// binary directory) names that key in the reason.
    fn from_config(error: ConfigError, own: &KeyPath) -> Self {
        match error.key.strip_prefix(own) {
            Some(key) => Self {
                key,
                reason: error.reason,
            },
            None => Self {
                key: KeyPath::root(),
                reason: format!("{}: {}", error.key, error.reason),
            },
        }
    }
}

impl fmt::Display for ToolsetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.key.is_root() {
            write!(f, "{}: ", self.key)?;
        }
        f.write_str(&self.reason)
    }
}

impl std::error::Error for ToolsetError {}

/// Validates `spec` as the toolset `name`, exactly as loading `doozers.toml` validates a
/// `[toolset.<name>]` table:
///
/// - the keys and values: which keys fit a stdio or a remote toolset, `command`, `url`, `env`
///   names, `auth`, durations, skill directories, and the sandbox grants against the data root and
///   the socket directory;
/// - credentials: each reference is resolved now (`secrets`, or the environment);
/// - the name: it must not be used by any other toolset, ignoring case. Providers and channels
///   have their own names, so they don't count. The toolset `ctx.replacing`, if any, is the one
///   being edited or renamed, so it doesn't count either: adding a toolset passes `None`, editing
///   passes its own name, and renaming passes its old name (so the new name only has to be free of
///   every other toolset, even if it differs from the old one only in case);
/// - binary directories: the toolset's `write` and `unix` grants must not overlap the directory of
///   a binary Doozers runs (the `doozers` binary, plugins, every stdio server including this one),
///   and no other instance's grant may overlap the directory of this toolset's server. Another
///   instance's own problems are not this toolset's, and the toolset being replaced is not
///   another instance: it is left out of these checks.
///
/// The instance's `config_hash` is [`ToolsetSpec::config_hash`].
///
/// # Errors
///
/// The first problem found, with the key of `spec` that has it.
pub fn validate_toolset(
    name: &str,
    spec: &ToolsetSpec,
    ctx: &ToolsetContext<'_>,
) -> Result<ToolsetInstance, ToolsetError> {
    // A spec isn't in a file; errors lose the file name anyway.
    let file = Path::new("");
    let own = KeyPath::root().key(Kind::Toolset.as_str()).key(name);
    let relative = |error: ConfigError| ToolsetError::from_config(error, &own);

    let resolver = Resolver {
        secrets: ctx.secrets,
        env: ctx.options.env,
    };
    let validation = Ctx {
        file,
        root: ctx.root,
        secret_key_file: &ctx.config.core.secret_key_file,
        builtins: &ctx.options.builtins,
        resolver: &resolver,
        unknown: RefCell::default(),
        legacy_auth: RefCell::default(),
    };
    let instance = validation
        .toolset(name, spec.clone(), spec.config_hash())
        .map_err(relative)?;

    let config = ctx.config;
    if let Some(other) = toolset_named(config, name, ctx.replacing) {
        return Err(ToolsetError {
            key: KeyPath::root(),
            reason: name_clash(Kind::Toolset, other.as_str(), name),
        });
    }

    let toolsets: Vec<&ToolsetInstance> = config
        .toolsets
        .values()
        .filter(|other| Some(&other.name) != ctx.replacing)
        .chain([&instance])
        .collect();
    check_binary_dirs(
        file,
        ctx.root,
        ctx.options,
        config.channels.values(),
        config.environments.values(),
        &toolsets,
        Some(&instance.name),
    )
    .map_err(relative)?;
    Ok(instance)
}

/// The toolset of `config` whose name is `name` ignoring ASCII case, other than the toolset
/// `replacing`. The one rule for the name of a toolset, whether it is validated or the running
/// configuration is changed: toolset names key data directories and tool prefixes, so they are
/// unique among toolsets, ignoring case. A provider or channel of the same name is another
/// instance with its own state.
pub(super) fn toolset_named<'a>(
    config: &'a Config,
    name: &str,
    replacing: Option<&InstanceName>,
) -> Option<&'a InstanceName> {
    config
        .toolsets
        .keys()
        .filter(|other| Some(*other) != replacing)
        .find(|other| other.as_str().eq_ignore_ascii_case(name))
}

/// Why `name` can't be the name of a `kind` instance next to the existing `[kind.other_name]`.
pub(super) fn name_clash(kind: Kind, other_name: &str, name: &str) -> String {
    format!(
        "{kind} names must be unique, ignoring case, and `[{kind}.{other_name}]` also uses \
         {name:?}"
    )
}

/// Checks the sandbox grants of `channels`, `environments`, and `toolsets` (all validated) against
/// the directories holding the binaries and skills Doozers reads or runs. Errors are in `file`.
///
/// Directories holding binaries Doozers runs may be read but not written by any plugin: the
/// `doozers` binary, each launched channel and environment plugin, and each stdio server, as found
/// now. A toolset's skill directories are read by the core for the model (PLAN section 6.6), so no
/// plugin may write there, so none can race those reads; they must not overlap the plugins' data
/// directories.
///
/// With `focus`, the toolset just validated (one of `toolsets`), only what involves it is checked:
/// its own grants and skills against everything, and every other instance's grants against its
/// binary and skill directories. Without, everything is checked, as when loading `doozers.toml`.
pub(super) fn check_binary_dirs<'a>(
    file: &Path,
    root: &DataRoot,
    options: &LoadOptions<'_>,
    channels: impl IntoIterator<Item = &'a ChannelInstance>,
    environments: impl IntoIterator<Item = &'a EnvironmentInstance>,
    toolsets: &[&'a ToolsetInstance],
    focus: Option<&InstanceName>,
) -> Result<(), ConfigError> {
    let env = options.env;
    let is_focus = |toolset: &InstanceName| focus == Some(toolset);

    let mut binary_dirs = BinaryDirs::default();
    // What the focused toolset alone contributes to `binary_dirs`.
    let mut focus_dirs = BinaryDirs::default();
    if let Some(exe) = &options.doozers_exe {
        binary_dirs.add(exe, "the doozers binary".to_owned());
    }
    let mut sandboxes: Vec<(Kind, &InstanceName, &Sandbox)> = Vec::new();
    for channel in channels {
        if let ChannelRuntime::Plugin(launch) = &channel.runtime {
            if let Some(binary) = discover_plugin(root, Kind::Channel, &channel.component, env) {
                let what = format!("channel {}'s plugin, {}", channel.name, binary.display());
                binary_dirs.add(&binary, what);
            }
            sandboxes.push((Kind::Channel, &channel.name, &launch.sandbox));
        }
    }
    for environment in environments {
        if let EnvironmentRuntime::Plugin(launch) = &environment.runtime {
            if let Some(binary) =
                discover_plugin(root, Kind::Environment, &environment.component, env)
            {
                let what = format!(
                    "environment {}'s plugin, {}",
                    environment.name,
                    binary.display()
                );
                binary_dirs.add(&binary, what);
            }
            sandboxes.push((Kind::Environment, &environment.name, &launch.sandbox));
        }
    }
    for toolset in toolsets {
        if let ToolsetTransport::Stdio(stdio) = &toolset.transport {
            if let Some(binary) = find_program(&stdio.command, env) {
                let what = format!("toolset {}'s server, {}", toolset.name, binary.display());
                if is_focus(&toolset.name) {
                    focus_dirs.add(&binary, what.clone());
                }
                binary_dirs.add(&binary, what);
            }
            sandboxes.push((Kind::Toolset, &toolset.name, &stdio.sandbox));
        }
    }
    // Toolset skill directories are read by the core for the model (PLAN section 6.6): no
    // plugin may write there, so none can race those reads.
    for toolset in toolsets {
        for (i, dir) in toolset.skills.iter().enumerate() {
            if focus.is_none_or(|focus| focus == &toolset.name)
                && let Some(data_root) = Kind::ALL
                    .into_iter()
                    .map(|kind| root.plugin_data_root(kind))
                    .find(|data_root| sandbox::overlaps(dir, data_root))
            {
                return Err(ConfigError::at(
                    file,
                    KeyPath::root()
                        .key("toolset")
                        .key(toolset.name.as_str())
                        .key("skills")
                        .index(i),
                    format!(
                        "{} overlaps the plugins' data directories, {}",
                        dir.display(),
                        data_root.display()
                    ),
                ));
            }
            let what = format!("toolset {}'s skills", toolset.name);
            if is_focus(&toolset.name) {
                focus_dirs.add_dir(dir, what.clone());
            }
            binary_dirs.add_dir(dir, what);
        }
    }
    for (kind, name, sandbox) in sandboxes {
        let path = KeyPath::root()
            .key(kind.as_str())
            .key(name.as_str())
            .key("sandbox");
        let dirs = if focus.is_none() || (kind == Kind::Toolset && is_focus(name)) {
            &binary_dirs
        } else {
            &focus_dirs
        };
        dirs.check(file, &path, &sandbox.grants)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::*;
    use crate::config::{Auth, ConfigHash};

    /// The smallest valid `doozers.toml`.
    const MINIMAL: &str = "[owner]\nidentities = [\"web:owner\"]\n";

    /// The environment tests validate with: only `GITHUB_TOKEN` is set.
    fn test_env(name: &str) -> Option<OsString> {
        (name == "GITHUB_TOKEN").then(|| "env-github-token".into())
    }

    /// A data root with a loaded `doozers.toml` and `secrets.toml`.
    struct Fixture {
        _dir: TempDir,
        root: DataRoot,
        secrets: Secrets,
        options: LoadOptions<'static>,
        config: Config,
    }

    impl Fixture {
        fn new(doozers_toml: &str, secrets_toml: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
            std::fs::write(root.config_file(), format!("{MINIMAL}{doozers_toml}")).unwrap();
            std::fs::write(root.secrets_file(), secrets_toml).unwrap();
            std::fs::set_permissions(root.secrets_file(), std::fs::Permissions::from_mode(0o600))
                .unwrap();
            let options = LoadOptions {
                env: &test_env,
                doozers_exe: None,
                ..LoadOptions::default()
            };
            let config = Config::load_with(&root, &options).unwrap_or_else(|e| panic!("{e}"));
            let secrets = Secrets::load(&root.secrets_file()).unwrap_or_else(|e| panic!("{e}"));
            Self {
                _dir: dir,
                root,
                secrets,
                options,
                config,
            }
        }

        /// Validates `spec` as `name`, as an edit or rename of the toolset `replacing` if given.
        fn validate_replacing(
            &self,
            name: &str,
            replacing: Option<&str>,
            spec: Value,
        ) -> Result<ToolsetInstance, ToolsetError> {
            let spec = ToolsetSpec::from_json(&spec.to_string()).unwrap_or_else(|e| panic!("{e}"));
            let replacing = replacing.map(|name| InstanceName::new(name).unwrap());
            validate_toolset(
                name,
                &spec,
                &ToolsetContext {
                    root: &self.root,
                    secrets: &self.secrets,
                    options: &self.options,
                    config: &self.config,
                    replacing: replacing.as_ref(),
                },
            )
        }

        /// Validates `spec` as a toolset to add.
        fn validate(&self, name: &str, spec: Value) -> Result<ToolsetInstance, ToolsetError> {
            self.validate_replacing(name, None, spec)
        }

        #[track_caller]
        fn assert_valid(&self, name: &str, spec: Value) -> ToolsetInstance {
            self.validate(name, spec)
                .unwrap_or_else(|e| panic!("{name}: {e}"))
        }

        /// Asserts that `spec` is invalid at `key` (empty for the toolset as a whole), with a
        /// reason containing `reason`.
        #[track_caller]
        fn assert_invalid(&self, name: &str, spec: Value, key: &str, reason: &str) {
            let err = self
                .validate(name, spec)
                .expect_err("the spec should be invalid");
            assert_eq!(err.key.to_string(), key, "{err}");
            assert!(
                err.reason.contains(reason),
                "{err}\nexpected reason: {reason}"
            );
        }
    }

    fn executable(dir: &Path, relative: &str) -> PathBuf {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn a_valid_spec_becomes_an_instance() {
        let fixture = Fixture::new("", "");
        let remote = fixture.assert_valid(
            "github",
            json!({ "url": "https://api.githubcopilot.com/mcp/", "parallel": true,
                    "deadline": "90s", "skills": ["/srv/skills"] }),
        );
        assert_eq!(remote.name.as_str(), "github");
        assert!(remote.parallel);
        assert_eq!(remote.deadline, std::time::Duration::from_secs(90));
        assert_eq!(remote.skills, [PathBuf::from("/srv/skills")]);
        assert!(matches!(remote.transport, ToolsetTransport::Http(_)));

        let shell = fixture.assert_valid("shell", json!({ "command": "/bin/shell" }));
        let ToolsetTransport::Stdio(stdio) = &shell.transport else {
            panic!("{shell:?}");
        };
        assert_eq!(stdio.command, "/bin/shell");
    }

    #[test]
    fn specs_read_from_toml_and_json_alike() {
        let from_toml: ToolsetSpec = toml::from_str(
            "command = \"/bin/files\"\nargs = [\"/docs\"]\nidle_stop = \"5m\"\n\
             env = { TOKEN = { secret = \"files\" }, LOG_LEVEL = \"debug\" }\n\
             sandbox = { network = [\"tcp:443\"], read = [\"/docs\"] }\n",
        )
        .unwrap();
        let from_json = ToolsetSpec::from_json(
            r#"{ "command": "/bin/files", "args": ["/docs"], "idle_stop": "5m",
                 "env": { "TOKEN": { "secret": "files" }, "LOG_LEVEL": "debug" },
                 "sandbox": { "network": ["tcp:443"], "read": ["/docs"] } }"#,
        )
        .unwrap();
        assert_eq!(from_toml, from_json);

        // What the spec serializes to reads back as the same spec.
        let again = ToolsetSpec::from_json(&serde_json::to_string(&from_json).unwrap()).unwrap();
        assert_eq!(again, from_json);

        let err = ToolsetSpec::from_json(r#"{ "args": ["a", 1] }"#).unwrap_err();
        assert_eq!(err.key.to_string(), "args[1]", "{err}");
        let err = ToolsetSpec::from_json("{ not json").unwrap_err();
        assert!(err.key.is_root(), "{err}");
    }

    #[test]
    fn a_spec_round_trips_through_toml_text_with_references_as_written() {
        let spec = ToolsetSpec::from_toml(
            "url = \"https://files.example.com/mcp\"\ninsecure = true\ndeadline = \"90s\"\n\
             parallel = true\nskills = [\"/skills/files\"]\n\
             [auth]\nbearer = { secret = \"files\" }\n",
        )
        .unwrap();
        let text = spec.to_toml().unwrap();
        // The token is the reference, whatever it resolves to.
        assert!(text.contains("secret = \"files\""), "{text}");
        assert_eq!(ToolsetSpec::from_toml(&text).unwrap(), spec, "{text}");
        // And the same spec as the JSON the database stores.
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(ToolsetSpec::from_json(&json).unwrap(), spec);
        assert_eq!(
            ToolsetSpec::default().to_toml().unwrap(),
            "",
            "an empty spec is empty text"
        );
    }

    #[test]
    fn toml_text_that_is_not_a_spec_is_refused_at_the_key() {
        for (text, key, reason) in [
            ("url = \n", "", "invalid TOML at line 1, column "),
            (
                "url = \"https://x.example.com/mcp\"\nparallel = \"yes\"\n",
                "parallel",
                "invalid type",
            ),
            ("skills = [\"/a\", 2]\n", "skills[1]", "invalid type"),
            ("ulr = \"x\"\n", "ulr", "unknown key"),
            ("[sandbox]\nredd = []\n", "sandbox.redd", "unknown key"),
            ("deadline = \"soon\"\n", "deadline", ""),
        ] {
            let err = ToolsetSpec::from_toml(text).unwrap_err();
            assert_eq!(err.key.to_string(), key, "{text:?}: {err}");
            assert!(err.reason.contains(reason), "{text:?}: {err}");
        }
    }

    #[test]
    fn credential_references_resolve() {
        let fixture = Fixture::new("", "files = \"s3cret\"\n");
        let github = fixture.assert_valid(
            "github",
            json!({ "url": "https://x", "auth": { "bearer": { "env": "GITHUB_TOKEN" } } }),
        );
        let ToolsetTransport::Http(remote) = &github.transport else {
            panic!("{github:?}");
        };
        let Some(Auth::Bearer(token)) = &remote.auth else {
            panic!("{remote:?}");
        };
        assert_eq!(token.expose(), "env-github-token");

        let files = fixture.assert_valid(
            "files",
            json!({ "command": "/bin/files",
                    "env": { "TOKEN": { "secret": "files" }, "LOG_LEVEL": "debug" } }),
        );
        let ToolsetTransport::Stdio(stdio) = &files.transport else {
            panic!("{files:?}");
        };
        assert_eq!(stdio.env["TOKEN"].expose(), "s3cret");
        assert_eq!(stdio.env["LOG_LEVEL"].expose(), "debug");
    }

    #[test]
    fn basic_authentication_takes_a_user_name_and_a_password_credential() {
        let fixture = Fixture::new("", "files = \"s3cret\"\n");
        let basic = |password: serde_json::Value| {
            fixture.assert_valid(
                "files",
                json!({ "url": "https://x",
                        "auth": { "basic": { "username": "alice", "password": password } } }),
            )
        };
        for (password, expected) in [
            (json!("literal-pw"), "literal-pw"),
            (json!({ "secret": "files" }), "s3cret"),
            (json!({ "env": "GITHUB_TOKEN" }), "env-github-token"),
        ] {
            let instance = basic(password);
            let ToolsetTransport::Http(remote) = &instance.transport else {
                panic!("{instance:?}");
            };
            let Some(Auth::Basic { username, password }) = &remote.auth else {
                panic!("{remote:?}");
            };
            assert_eq!(username, "alice");
            assert_eq!(password.expose(), expected);
        }
    }

    #[test]
    fn basic_authentication_errors_name_the_key_and_never_show_values() {
        let fixture = Fixture::new("", "files = \"s3cret\"\n");
        let url = "https://x";
        let cases = [
            (
                json!({ "url": url, "auth": { "basic": "98765432" } }),
                "auth.basic",
                "must be a table",
            ),
            (
                json!({ "url": url, "auth": { "basic": { "password": "p" } } }),
                "auth.basic",
                "missing field `username`",
            ),
            (
                json!({ "url": url, "auth": { "basic": { "username": "alice" } } }),
                "auth.basic",
                "missing field `password`",
            ),
            (
                json!({ "url": url, "auth": { "basic": { "username": "", "password": "p" } } }),
                "auth.basic.username",
                "must not be empty",
            ),
            (
                json!({ "url": url, "auth": { "basic": { "username": "a:b", "password": "p" } } }),
                "auth.basic.username",
                "must not contain `:`",
            ),
            (
                json!({ "url": url, "auth": { "basic": { "username": 98765432, "password": "p" } } }),
                "auth.basic.username",
                "must be a string",
            ),
            (
                json!({ "url": url,
                        "auth": { "basic": { "username": "a", "password": { "secret": "nope" } } } }),
                "auth.basic.password",
                "no secret \"nope\" in",
            ),
            (
                json!({ "url": url, "auth": { "basic": { "username": "a", "password": [] } } }),
                "auth.basic.password",
                "not array",
            ),
            (
                json!({ "url": url,
                        "auth": { "basic": { "username": "a", "password": "p" },
                                  "bearer": "t" } }),
                "auth",
                "must be { bearer = ... }, { basic = { ... } }, or { oauth",
            ),
        ];
        for (spec, key, reason) in cases {
            let shown = spec.to_string();
            fixture.assert_invalid("t", spec, key, reason);
            let err = fixture
                .validate("t", serde_json::from_str(&shown).unwrap())
                .unwrap_err();
            assert!(!format!("{err} {err:?}").contains("98765432"), "{err}");
        }
    }

    #[test]
    fn credential_errors_name_the_key_and_never_show_values() {
        let fixture = Fixture::new("", "files = \"s3cret\"\n");
        let cases = [
            (
                json!({ "url": "https://x", "auth": { "bearer": { "env": "UNSET" } } }),
                "auth.bearer",
                "environment variable UNSET is not set",
            ),
            (
                json!({ "url": "https://x", "auth": { "bearer": { "secret": "nope" } } }),
                "auth.bearer",
                "no secret \"nope\" in",
            ),
            (
                json!({ "command": "/x", "env": { "A": { "secret": "nope" } } }),
                "env.A",
                "no secret",
            ),
            (
                json!({ "command": "/x", "env": { "A": { "env": 1 } } }),
                "env.A",
                "non-empty string",
            ),
            (
                json!({ "command": "/x", "env": { "A": 98765432 } }),
                "env.A",
                "not integer",
            ),
            (
                json!({ "command": "/x", "env": "98765432" }),
                "env",
                "must be a table",
            ),
            (
                json!({ "url": "https://x", "auth": { "bearer": [] } }),
                "auth.bearer",
                "not array",
            ),
            (
                json!({ "url": "https://x", "auth": "98765432" }),
                "auth",
                "must be { bearer = ... }",
            ),
            (
                json!({ "command": "/x", "auth": { "bearer": "t" } }),
                "auth",
                "without `url`",
            ),
            (
                json!({ "url": "https://x", "env": { "A": "b" } }),
                "env",
                "remote toolset",
            ),
        ];
        for (spec, key, reason) in cases {
            let shown = spec.to_string();
            fixture.assert_invalid("t", spec, key, reason);
            let err = fixture
                .validate("t", serde_json::from_str(&shown).unwrap())
                .unwrap_err();
            assert!(!format!("{err} {err:?}").contains("98765432"), "{err}");
        }

        // A plain value is kept in the spec, but `Debug` leaves `env` and `auth` out.
        let spec =
            ToolsetSpec::from_json(r#"{ "command": "/x", "env": { "A": "hunter2" } }"#).unwrap();
        assert!(!format!("{spec:?}").contains("hunter2"));
    }

    #[test]
    fn env_names_are_checked_and_derived_ones_are_refused() {
        let fixture = Fixture::new("", "");
        for name in crate::sandbox::DERIVED_ENV {
            fixture.assert_invalid(
                "t",
                json!({ "command": "/x", "env": { name: "v" } }),
                &format!("env.{name}"),
                "is set by Doozers",
            );
        }
        fixture.assert_invalid(
            "t",
            json!({ "command": "/x", "env": { "A=B": "c" } }),
            "env.\"A=B\"",
            "invalid environment variable name",
        );
        fixture.assert_valid("t", json!({ "command": "/x", "env": { "A_B": "c" } }));
    }

    /// The environment a stdio instance's server gets from `env`, by name, as plain text.
    fn server_env(instance: &ToolsetInstance) -> Vec<(String, String)> {
        let ToolsetTransport::Stdio(stdio) = &instance.transport else {
            panic!("{instance:?}");
        };
        stdio
            .env
            .iter()
            .map(|(name, value)| (name.clone(), value.expose().to_owned()))
            .collect()
    }

    #[test]
    fn fields_are_the_settings_an_instance_fills_in_as_environment_variables() {
        let fixture = Fixture::new("", "");
        let instance = fixture.assert_valid(
            "github",
            json!({
                "command": "/bin/github",
                "fields": {
                    "GITHUB_TOKEN": { "label": "GitHub token", "help": "A classic token.",
                                      "secret": true },
                    "GITHUB_HOST": { "default": "github.com" },
                    "GITHUB_ORG": { "required": false },
                },
                "env": { "GITHUB_TOKEN": "ghp_secret", "LOG": "debug" },
            }),
        );
        // By name, a field labelled by its name unless it says otherwise.
        let declared: Vec<_> = instance
            .fields
            .iter()
            .map(|f| (f.key.as_str(), f.label.as_str(), f.required, f.secret))
            .collect();
        assert_eq!(
            declared,
            [
                ("GITHUB_HOST", "GITHUB_HOST", false, false),
                ("GITHUB_ORG", "GITHUB_ORG", false, false),
                ("GITHUB_TOKEN", "GitHub token", true, true),
            ]
        );
        assert_eq!(instance.fields[2].help, "A classic token.");
        assert_eq!(
            instance.fields[0].default,
            Some(Value::from("github.com")),
            "{:?}",
            instance.fields
        );
        // The server gets what `env` sets, and a default for a field `env` leaves out. An optional
        // field with neither isn't in its environment.
        assert_eq!(
            server_env(&instance),
            [
                ("GITHUB_HOST".to_owned(), "github.com".to_owned()),
                ("GITHUB_TOKEN".to_owned(), "ghp_secret".to_owned()),
                ("LOG".to_owned(), "debug".to_owned()),
            ]
        );
        // `env` wins over a default.
        let set = fixture.assert_valid(
            "github",
            json!({
                "command": "/bin/github",
                "fields": { "GITHUB_HOST": { "default": "github.com" } },
                "env": { "GITHUB_HOST": "ghe.example.com" },
            }),
        );
        assert_eq!(
            server_env(&set),
            [("GITHUB_HOST".to_owned(), "ghe.example.com".to_owned())]
        );
        // A blank value is unset: an optional variable is left out, and one with a default gets it.
        let blank = fixture.assert_valid(
            "github",
            json!({
                "command": "/bin/github",
                "fields": { "GITHUB_HOST": { "default": "github.com" }, "GITHUB_ORG": { "required": false } },
                "env": { "GITHUB_HOST": " ", "GITHUB_ORG": "", "LOG": "" },
            }),
        );
        assert_eq!(
            server_env(&blank),
            [
                ("GITHUB_HOST".to_owned(), "github.com".to_owned()),
                // Not a declared field, so it is the server's to read as it likes.
                ("LOG".to_owned(), String::new()),
            ]
        );
        // A server that declares none has none.
        let none = fixture.assert_valid("shell", json!({ "command": "/bin/shell" }));
        assert!(none.fields.is_empty());
    }

    #[test]
    fn a_required_field_without_a_value_is_refused_at_its_env_key() {
        let fixture = Fixture::new("", "");
        let fields = json!({ "GITHUB_TOKEN": { "label": "GitHub token", "secret": true } });
        fixture.assert_invalid(
            "github",
            json!({ "command": "/x", "fields": fields }),
            "env.GITHUB_TOKEN",
            "is required (declared in `fields`)",
        );
        // A blank value is no value, as it is for the settings of a plugin.
        for blank in ["", "  "] {
            fixture.assert_invalid(
                "github",
                json!({ "command": "/x", "fields": fields, "env": { "GITHUB_TOKEN": blank } }),
                "env.GITHUB_TOKEN",
                "is required",
            );
        }
        // A secret set through a reference counts, and so does one from the environment.
        let from_env = fixture.assert_valid(
            "github",
            json!({ "command": "/x", "fields": fields,
                    "env": { "GITHUB_TOKEN": { "env": "GITHUB_TOKEN" } } }),
        );
        assert_eq!(
            server_env(&from_env),
            [("GITHUB_TOKEN".to_owned(), "env-github-token".to_owned())]
        );
        // The refusal names the key and never a value of the instance.
        let err = fixture
            .validate(
                "github",
                json!({ "command": "/x", "fields": fields, "env": { "OTHER": "hunter2-secret" } }),
            )
            .unwrap_err();
        assert!(
            !format!("{err} {err:?}").contains("hunter2-secret"),
            "{err}"
        );
    }

    #[test]
    fn bad_fields_are_refused_at_their_key() {
        let fixture = Fixture::new("", "");
        let cases = [
            (
                json!({ "A=B": {} }),
                "fields.\"A=B\"",
                "must be an environment variable name",
            ),
            (
                json!({ "1ST": {} }),
                "fields.1ST",
                "must be an environment variable name",
            ),
            (json!({ "PATH": {} }), "fields.PATH", "is set by Doozers"),
            (
                json!({ "TOKEN": { "secret": true, "default": "x" } }),
                "fields.TOKEN.default",
                "a secret has no default",
            ),
            (
                json!({ "TOKEN": { "required": true, "default": "x" } }),
                "fields.TOKEN.default",
                "a required field has no default",
            ),
        ];
        for (fields, key, reason) in cases {
            fixture.assert_invalid(
                "t",
                json!({ "command": "/x", "fields": fields, "env": { "TOKEN": "t" } }),
                key,
                reason,
            );
        }
        // A remote toolset has no environment to fill in.
        fixture.assert_invalid(
            "t",
            json!({ "url": "https://x", "fields": { "TOKEN": {} } }),
            "fields",
            "remote toolset",
        );
    }

    #[test]
    fn fields_read_from_a_table_and_round_trip() {
        let spec = ToolsetSpec::from_toml(
            "command = \"/bin/github\"\n\
             [fields]\nGITHUB_TOKEN = { label = \"GitHub token\", secret = true }\n\
             [fields.GITHUB_HOST]\nhelp = \"The server.\"\ndefault = \"github.com\"\n",
        )
        .unwrap();
        let fields = spec.fields.as_ref().unwrap();
        assert_eq!(
            fields["GITHUB_TOKEN"].label.as_deref(),
            Some("GitHub token")
        );
        assert_eq!(fields["GITHUB_TOKEN"].secret, Some(true));
        assert_eq!(fields["GITHUB_HOST"].default.as_deref(), Some("github.com"));
        assert_eq!(
            ToolsetSpec::from_toml(&spec.to_toml().unwrap()).unwrap(),
            spec
        );
        let json = serde_json::to_string(&spec).unwrap();
        assert_eq!(ToolsetSpec::from_json(&json).unwrap(), spec);
        // The hash sees the fields.
        let mut without = spec.clone();
        without.fields = None;
        assert_ne!(spec.config_hash(), without.config_hash());
    }

    #[test]
    fn a_doozers_toml_table_declares_fields_and_the_instance_fills_them() {
        let fixture = Fixture::new(
            "\n[toolset.github]\ncommand = \"/bin/github\"\n\
             fields = { GITHUB_TOKEN = { label = \"GitHub token\", secret = true } }\n\
             env = { GITHUB_TOKEN = { env = \"GITHUB_TOKEN\" } }\n",
            "",
        );
        let github = &fixture.config.toolsets["github"];
        assert_eq!(github.fields.len(), 1);
        assert_eq!(github.fields[0].key, "GITHUB_TOKEN");
        assert_eq!(
            server_env(github),
            [("GITHUB_TOKEN".to_owned(), "env-github-token".to_owned())]
        );
    }

    #[test]
    fn rules_name_the_key_they_apply_to() {
        let fixture = Fixture::new("", "");
        let cases = [
            (
                json!({ "url": "https://x", "args": [] }),
                "args",
                "remote toolset",
            ),
            (
                json!({ "url": "https://x", "command": "/bin/x" }),
                "command",
                "remote toolset",
            ),
            (
                json!({ "url": "https://x", "idle_stop": "1m" }),
                "idle_stop",
                "remote toolset",
            ),
            (
                json!({ "url": "https://x", "unsandboxed": true }),
                "unsandboxed",
                "remote toolset",
            ),
            (
                json!({ "url": "https://x", "sandbox": {} }),
                "sandbox",
                "remote toolset",
            ),
            (
                json!({ "url": "https://x", "auth": { "oauth": { "client_secret": "s" } } }),
                "auth.oauth.client_secret",
                "needs `client_id`",
            ),
            (
                json!({ "url": "https://x", "deadline": "0s" }),
                "deadline",
                "must be longer than 0s",
            ),
            (
                json!({ "command": "/x", "idle_stop": "0s" }),
                "idle_stop",
                "must be longer than 0s",
            ),
            (
                json!({ "command": "relative/x" }),
                "command",
                "absolute path or a program name",
            ),
            (
                json!({ "url": "http://example.com/mcp" }),
                "url",
                "insecure = true",
            ),
            (
                json!({ "url": "https://x", "skills": ["relative"] }),
                "skills[0]",
                "must be an absolute path",
            ),
            (
                json!({ "command": "/x", "sandbox": { "read": ["relative"] } }),
                "sandbox.read[0]",
                "not an absolute path",
            ),
            (
                json!({ "command": "/x", "sandbox": { "write": [fixture.root.root()] } }),
                "sandbox.write[0]",
                "overlaps the data root",
            ),
            (
                json!({ "command": "/x", "sandbox": { "unix": [fixture.root.socket_dir()] } }),
                "sandbox.unix[0]",
                "overlaps",
            ),
            (
                json!({ "command": "/x", "sandbox": { "min_abi": 0 } }),
                "sandbox.min_abi",
                "at least 1",
            ),
            (
                json!({ "command": "/x", "unsandboxed": true, "sandbox": {} }),
                "sandbox",
                "no effect",
            ),
        ];
        for (spec, key, reason) in cases {
            fixture.assert_invalid("t", spec, key, reason);
        }
        // Skills may not overlap any kind's data directories.
        for kind in Kind::ALL {
            let data_root = fixture.root.plugin_data_root(kind);
            fixture.assert_invalid(
                "t",
                json!({ "url": "https://x", "skills": [data_root] }),
                "skills[0]",
                "overlaps the plugins' data directories",
            );
        }
        // The name is checked too, as the toolset as a whole.
        fixture.assert_invalid(
            "bad name",
            json!({ "command": "/x" }),
            "",
            "invalid instance",
        );
    }

    #[test]
    fn a_name_a_provider_or_a_channel_has_is_free() {
        let fixture = Fixture::new(
            "[provider.anthropic]\n[channel.web]\n[toolset.github]\ncommand = \"/bin/github\"\n",
            "",
        );
        let spec = json!({ "url": "https://y" });
        // Providers and channels have their own names.
        fixture.assert_valid("web", spec.clone());
        fixture.assert_valid("Anthropic", spec.clone());
        // Another toolset differing only in case is a clash, as in `doozers.toml`.
        fixture.assert_invalid(
            "GitHub",
            spec.clone(),
            "",
            "toolset names must be unique, ignoring case, and `[toolset.github]` also uses",
        );
        // Replacing the toolset of exactly this name (an edit) is not a clash.
        let replaced = fixture
            .validate_replacing("github", Some("github"), spec.clone())
            .unwrap();
        assert_eq!(replaced.name.as_str(), "github");
        fixture.assert_valid("other", spec);
    }

    #[test]
    fn adding_over_an_existing_name_is_refused() {
        let fixture = Fixture::new("[toolset.github]\ncommand = \"/bin/github\"\n", "");
        let spec = json!({ "url": "https://y" });
        // Without a toolset being replaced, even the toolset of exactly this name is a clash.
        fixture.assert_invalid("github", spec.clone(), "", "`[toolset.github]` also uses");
        // Replacing some other toolset doesn't exempt it.
        let err = fixture
            .validate_replacing("github", Some("other"), spec)
            .unwrap_err();
        assert!(err.reason.contains("`[toolset.github]` also uses"), "{err}");
    }

    #[test]
    fn renaming_needs_a_free_name_but_may_change_only_the_case() {
        let fixture = Fixture::new(
            "[toolset.github]\ncommand = \"/bin/github\"\n[toolset.files]\ncommand = \"/bin/files\"\n\
             [channel.web]\n",
            "",
        );
        let spec = json!({ "url": "https://y" });
        // The old instance is exempt, so its name in another case is free.
        let renamed = fixture
            .validate_replacing("GitHub", Some("github"), spec.clone())
            .unwrap();
        assert_eq!(renamed.name.as_str(), "GitHub");
        let renamed = fixture
            .validate_replacing("hub", Some("github"), spec.clone())
            .unwrap();
        assert_eq!(renamed.name.as_str(), "hub");
        // Another toolset's name stays taken, in any case. A channel's name is free.
        for name in ["files", "Files"] {
            let err = fixture
                .validate_replacing(name, Some("github"), spec.clone())
                .unwrap_err();
            assert!(
                err.key.is_root() && err.reason.contains("`[toolset.files]` also uses"),
                "{err}"
            );
        }
        let renamed = fixture
            .validate_replacing("web", Some("github"), spec)
            .unwrap();
        assert_eq!(renamed.name.as_str(), "web");
    }

    #[test]
    fn the_replaced_toolset_is_not_checked_for_overlaps() {
        let tools = tempfile::tempdir().unwrap();
        let tools = tools.path();
        let a = tools.join("a");
        let server = executable(tools, "a/server");
        let fixture = Fixture::new(
            &format!(
                "[toolset.files]\ncommand = \"/bin/files\"\nsandbox = {{ write = [{a:?}] }}\n"
            ),
            "",
        );
        let spec = json!({ "command": server });
        // Added next to `files`, whose grant overlaps this server's directory.
        fixture.assert_invalid("srv", spec.clone(), "", "toolset.files.sandbox.write[0]");
        // Replacing `files` (an edit or a rename), its grants no longer count.
        fixture
            .validate_replacing("files", Some("files"), spec.clone())
            .unwrap();
        fixture
            .validate_replacing("srv", Some("files"), spec)
            .unwrap();
    }

    #[test]
    fn grants_must_not_overlap_binary_directories_of_other_instances() {
        let tools = tempfile::tempdir().unwrap();
        let tools = tools.path();
        let (a, b, c, d) = (
            tools.join("a"),
            tools.join("b"),
            tools.join("c"),
            tools.join("d"),
        );
        let files = executable(tools, "a/server");
        let fixture = Fixture::new(
            &format!(
                "[toolset.files]\ncommand = {files:?}\n\
                 [toolset.other]\ncommand = \"/bin/other\"\nsandbox = {{ write = [{b:?}] }}\n\
                 [toolset.drift]\ncommand = {:?}\n\
                 [toolset.wide]\ncommand = \"/bin/wide\"\nsandbox = {{ write = [{d:?}] }}\n",
                d.join("server")
            ),
            "",
        );

        // The toolset's own grants against another toolset's server.
        fixture.assert_invalid(
            "new",
            json!({ "command": "/bin/new", "sandbox": { "write": [&a] } }),
            "sandbox.write[0]",
            "toolset files's server",
        );
        fixture.assert_invalid(
            "new",
            json!({ "command": "/bin/new", "sandbox": { "unix": [a.join("x.sock")] } }),
            "sandbox.unix[0]",
            "toolset files's server",
        );
        fixture.assert_valid(
            "new",
            json!({ "command": "/bin/new", "sandbox": { "read": [&a] } }),
        );

        // And against its own server.
        let own = executable(tools, "c/server");
        fixture.assert_invalid(
            "mine",
            json!({ "command": own, "sandbox": { "write": [&c] } }),
            "sandbox.write[0]",
            "toolset mine's server",
        );

        // Another instance's grant against this toolset's server: the problem is that
        // instance's key, so it's named in the reason.
        let server = executable(tools, "b/server");
        fixture.assert_invalid(
            "srv",
            json!({ "command": server }),
            "",
            "toolset.other.sandbox.write[0]",
        );

        // Instances that already overlap (the binary appeared after loading) aren't blamed on
        // an unrelated toolset, though loading `doozers.toml` again refuses them.
        executable(tools, "d/server");
        fixture.assert_valid("unrelated", json!({ "url": "https://x" }));
        let err = Config::load_with(&fixture.root, &fixture.options).unwrap_err();
        assert_eq!(
            err.key.to_string(),
            "toolset.wide.sandbox.write[0]",
            "{err}"
        );
    }

    #[test]
    fn the_config_hash_follows_the_spec() {
        let hash = |json: &str| ToolsetSpec::from_json(json).unwrap().config_hash();
        let base = hash(r#"{ "command": "/x", "args": ["a"], "deadline": "5m" }"#);
        // Key order and the spelling of a duration don't matter; a changed value does.
        assert_eq!(
            base,
            hash(r#"{ "deadline": "300s", "args": ["a"], "command": "/x" }"#)
        );
        assert_ne!(
            base,
            hash(r#"{ "command": "/x", "args": ["b"], "deadline": "5m" }"#)
        );
        assert_ne!(base, ConfigHash::of(&toml::Table::new()));

        // The instance carries the spec's hash, and no secret value enters it.
        let spec = json!({ "command": "/bin/files", "env": { "TOKEN": { "secret": "files" } } });
        let one = Fixture::new("", "files = \"one\"\n").assert_valid("files", spec.clone());
        let two = Fixture::new("", "files = \"two\"\n").assert_valid("files", spec.clone());
        assert_eq!(one.config_hash, two.config_hash);
        assert_eq!(
            one.config_hash,
            ToolsetSpec::from_json(&spec.to_string())
                .unwrap()
                .config_hash()
        );
    }

    #[test]
    fn a_toolset_in_doozers_toml_keeps_the_hash_of_its_spec() {
        // Written the way `doozers.toml` has always hashed it (the table as written), a toolset
        // whose table holds only keys the spec has gets the same hash as that spec: the tool-list
        // cache key doesn't change.
        let fixture = Fixture::new(
            "[toolset.files]\ncommand = \"/bin/files\"\nargs = [\"/docs\"]\nparallel = true\n\
             env = { TOKEN = { secret = \"files\" } }\n",
            "files = \"two\"\n",
        );
        let spec = ToolsetSpec::from_json(
            r#"{ "command": "/bin/files", "args": ["/docs"], "parallel": true,
                 "env": { "TOKEN": { "secret": "files" } } }"#,
        )
        .unwrap();
        assert_eq!(
            fixture.config.toolsets["files"].config_hash,
            spec.config_hash()
        );
    }
}
