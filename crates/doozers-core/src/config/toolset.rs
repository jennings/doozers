//! What the toolsets of `doozers.toml` and the database share: [`ToolsetError`], the rules for a
//! toolset's name, the check of the plugins' binary directories, and the remote MCP server an
//! instance of the built-in `mcp` plugin is (PLAN section 7.10).
//!
//! A stdio `[toolset.<name>]` table is read by loading `doozers.toml` (`Ctx::toolset_plugin`) as
//! the plugin `<name>`. A remote server is a [`ToolsetSpec`], the settings of an `mcp` instance in
//! the shape of that table, which [`remote_toolset`] turns into a running [`ToolsetInstance`].

use std::cell::RefCell;
use std::fmt;
use std::path::Path;

use doozers_types::Kind;

use super::discovery::{discover_plugin, find_program};
use super::error::{ConfigError, KeyPath};
use super::hash::ConfigHash;
use super::instances::{
    ChannelInstance, ChannelRuntime, Ctx, EnvironmentInstance, EnvironmentRuntime, Sandbox,
    ToolsetInstance, ToolsetPlugin, ToolsetSpec,
};
use super::names::InstanceName;
use super::sandbox::{self, BinaryDirs};
use super::secrets::{Resolver, Secrets};
use super::{Builtins, Config, LoadOptions};
use crate::net::AddressPolicy;
use crate::paths::DataRoot;
use doozers_store::InstanceId;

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
    /// `error`, which `Ctx` raised for the toolset whose table is `own` (`toolset.<name>`). A
    /// problem at another key names that key in the reason.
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

/// What [`remote_toolset`] needs to resolve a credential that is a reference. The toolset
/// instances hold their credentials as values in the secret store, so the instance host passes no
/// secrets and no environment. They stay for a caller that reads a spec with references from
/// `secrets.toml` or the environment, as the tests' helpers do.
pub struct RemoteContext<'a> {
    /// The data root: the toolset's skill directories must not overlap its plugins' data.
    pub root: &'a DataRoot,
    /// The secrets that `{ secret = "name" }` references resolve against.
    pub secrets: &'a Secrets,
    /// Looks up an environment variable, for `{ env = "NAME" }` references.
    pub env: &'a dyn Fn(&str) -> Option<std::ffi::OsString>,
}

/// The remote MCP server `spec` describes, as the running instance `id` called `name`, with its
/// connections limited by `addresses` and its tool-list cache keyed by `config_hash`: the keys and
/// values (`url`, `auth`, durations, skill directories) are checked as in a `[toolset.<name>]`
/// table, and each credential is resolved now (a string is the value; a reference is looked up in
/// the context's secrets or the environment).
///
/// # Errors
///
/// The first problem found, with the key of `spec` that has it.
pub fn remote_toolset(
    ctx: &RemoteContext<'_>,
    id: InstanceId,
    name: &str,
    spec: &ToolsetSpec,
    addresses: AddressPolicy,
    config_hash: ConfigHash,
) -> Result<ToolsetInstance, ToolsetError> {
    let own = KeyPath::root().key(Kind::Toolset.as_str()).key(name);
    let resolver = Resolver {
        secrets: ctx.secrets,
        env: ctx.env,
    };
    let validation = Ctx {
        // A spec isn't in a file; errors lose the file name anyway.
        file: Path::new(""),
        root: ctx.root,
        secret_key_file: Path::new(""),
        builtins: &Builtins::V1,
        resolver: &resolver,
        unknown: RefCell::default(),
        legacy_auth: RefCell::default(),
    };
    validation
        .remote_toolset(id, name, spec.clone(), addresses, config_hash)
        .map_err(|error| ToolsetError::from_config(error, &own))
}

/// The toolset of `config` whose name is `name` ignoring ASCII case, other than the toolset
/// `replacing`. The one rule for the name of a running toolset, whether it is added or renamed in
/// the running configuration: names key tool prefixes, and are unique among toolsets, ignoring
/// case. A provider or channel of the same name is another instance with its own state.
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

/// The hash of a plugin's table and an instance's settings, for the tool-list cache (PLAN section
/// 7.9): the plugin's own hash and the instance's settings with every secret redacted, so it never
/// depends on (or reveals) a secret value.
pub(crate) fn instance_hash(plugin: &ConfigHash, settings: &serde_json::Value) -> ConfigHash {
    let mut table = toml::Table::new();
    table.insert("plugin".to_owned(), toml::Value::String(plugin.to_string()));
    table.insert(
        "settings".to_owned(),
        // Settings hold no `null` (blank values are left out), so they read as TOML values.
        toml::Value::try_from(settings)
            .unwrap_or_else(|_| toml::Value::String(settings.to_string())),
    );
    ConfigHash::of(&table)
}

/// Checks the sandbox grants of `channels`, `environments`, and the stdio toolset `plugins` (all
/// validated) against the directories holding the binaries and skills Doozers reads or runs.
/// Errors are in `file`.
///
/// Directories holding binaries Doozers runs may be read but not written by any plugin: the
/// `doozers` binary, each launched channel and environment plugin, and each stdio server, as found
/// now. A toolset's skill directories are read by the core for the model (PLAN section 6.6), so no
/// plugin may write there, so none can race those reads; they must not overlap the plugins' data
/// directories.
pub(super) fn check_binary_dirs<'a>(
    file: &Path,
    root: &DataRoot,
    options: &LoadOptions<'_>,
    channels: impl IntoIterator<Item = &'a ChannelInstance>,
    environments: impl IntoIterator<Item = &'a EnvironmentInstance>,
    plugins: &[&'a ToolsetPlugin],
) -> Result<(), ConfigError> {
    let env = options.env;

    let mut binary_dirs = BinaryDirs::default();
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
    for plugin in plugins {
        if let Some(binary) = find_program(&plugin.server.command, env) {
            let what = format!("toolset {}'s server, {}", plugin.name, binary.display());
            binary_dirs.add(&binary, what);
        }
        sandboxes.push((Kind::Toolset, &plugin.name, &plugin.server.sandbox));
    }
    // Toolset skill directories are read by the core for the model (PLAN section 6.6): no
    // plugin may write there, so none can race those reads.
    for plugin in plugins {
        for (i, dir) in plugin.skills.iter().enumerate() {
            if let Some(data_root) = Kind::ALL
                .into_iter()
                .map(|kind| root.plugin_data_root(kind))
                .find(|data_root| sandbox::overlaps(dir, data_root))
            {
                return Err(ConfigError::at(
                    file,
                    KeyPath::root()
                        .key("toolset")
                        .key(plugin.name.as_str())
                        .key("skills")
                        .index(i),
                    format!(
                        "{} overlaps the plugins' data directories, {}",
                        dir.display(),
                        data_root.display()
                    ),
                ));
            }
            binary_dirs.add_dir(dir, format!("toolset {}'s skills", plugin.name));
        }
    }
    for (kind, name, sandbox) in sandboxes {
        let path = KeyPath::root()
            .key(kind.as_str())
            .key(name.as_str())
            .key("sandbox");
        binary_dirs.check(file, &path, &sandbox.grants)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::time::Duration;

    use doozers_store::InstanceId;
    use serde_json::json;

    use super::*;
    use crate::config::{Auth, ToolsetTransport};

    fn test_env(name: &str) -> Option<OsString> {
        (name == "GITHUB_TOKEN").then(|| "env-github-token".into())
    }

    fn secrets(text: &str) -> (tempfile::TempDir, DataRoot, Secrets) {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        std::fs::write(root.secrets_file(), text).unwrap();
        std::fs::set_permissions(root.secrets_file(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let secrets = Secrets::load(&root.secrets_file()).unwrap();
        (dir, root, secrets)
    }

    fn remote(
        text: &str,
        name: &str,
        spec: serde_json::Value,
    ) -> Result<ToolsetInstance, ToolsetError> {
        let (_dir, root, secrets) = secrets(text);
        let spec = ToolsetSpec::from_json(&spec.to_string()).unwrap_or_else(|e| panic!("{e}"));
        remote_toolset(
            &RemoteContext {
                root: &root,
                secrets: &secrets,
                env: &test_env,
            },
            InstanceId::new(7),
            name,
            &spec,
            AddressPolicy::unrestricted(),
            spec.config_hash(),
        )
    }

    #[test]
    fn a_remote_spec_becomes_an_instance_of_the_mcp_plugin() {
        let instance = remote(
            "",
            "github",
            json!({ "url": "https://api.githubcopilot.com/mcp/", "parallel": true,
                    "deadline": "90s", "skills": ["/srv/skills"] }),
        )
        .unwrap();
        assert_eq!(instance.id, InstanceId::new(7));
        assert_eq!(
            (instance.name.as_str(), instance.plugin.as_str()),
            ("github", "mcp")
        );
        assert!(instance.parallel);
        assert_eq!(instance.deadline, Duration::from_secs(90));
        assert_eq!(instance.skills, [std::path::PathBuf::from("/srv/skills")]);
        assert!(matches!(instance.transport, ToolsetTransport::Http(_)));
        assert!(!instance.addresses.is_restricted());
    }

    #[test]
    fn a_remote_spec_is_not_a_stdio_server() {
        let err = remote("", "files", json!({ "command": "/bin/files" })).unwrap_err();
        assert_eq!(err.key.to_string(), "command", "{err}");
        let err = remote(
            "",
            "files",
            json!({ "url": "https://x", "env": { "A": "b" } }),
        )
        .unwrap_err();
        assert_eq!(err.key.to_string(), "env", "{err}");
        let err = remote("", "files", json!({ "parallel": true })).unwrap_err();
        assert_eq!(err.key.to_string(), "url", "{err}");
    }

    #[test]
    fn credentials_are_values_or_references_that_resolve() {
        for (bearer, expected) in [
            (json!("literal"), "literal"),
            (json!({ "secret": "files" }), "s3cret"),
            (json!({ "env": "GITHUB_TOKEN" }), "env-github-token"),
        ] {
            let instance = remote(
                "files = \"s3cret\"\n",
                "github",
                json!({ "url": "https://x", "auth": { "bearer": bearer } }),
            )
            .unwrap();
            let ToolsetTransport::Http(remote) = &instance.transport else {
                panic!("{instance:?}");
            };
            let Some(Auth::Bearer(token)) = &remote.auth else {
                panic!("{remote:?}");
            };
            assert_eq!(token.expose(), expected);
        }
        let instance = remote(
            "",
            "files",
            json!({ "url": "https://x",
                    "auth": { "basic": { "username": "alice", "password": "pw" } } }),
        )
        .unwrap();
        let ToolsetTransport::Http(remote) = &instance.transport else {
            panic!("{instance:?}");
        };
        let Some(Auth::Basic { username, password }) = &remote.auth else {
            panic!("{remote:?}");
        };
        assert_eq!((username.as_str(), password.expose()), ("alice", "pw"));
    }

    #[test]
    fn credential_errors_name_the_key_and_never_show_values() {
        for (auth, key) in [
            (json!({ "bearer": { "secret": "missing" } }), "auth.bearer"),
            (
                json!({ "basic": { "username": "a:b", "password": "pw-secret" } }),
                "auth.basic.username",
            ),
            (json!({ "basic": { "username": "alice" } }), "auth.basic"),
            (
                json!({ "oauth": { "client_secret": "cs-secret" } }),
                "auth.oauth.client_secret",
            ),
        ] {
            let err = remote("", "files", json!({ "url": "https://x", "auth": auth })).unwrap_err();
            assert_eq!(err.key.to_string(), key, "{err}");
            assert!(!err.to_string().contains("secret\""), "{err}");
            assert!(!err.to_string().contains("pw-secret"), "{err}");
        }
    }

    #[test]
    fn a_plain_http_server_needs_insecure() {
        let err = remote(
            "",
            "files",
            json!({ "url": "http://files.example.com/mcp" }),
        )
        .unwrap_err();
        assert_eq!(err.key.to_string(), "url", "{err}");
        remote(
            "",
            "files",
            json!({ "url": "http://files.example.com/mcp", "insecure": true }),
        )
        .unwrap();
    }

    #[test]
    fn the_instance_hash_follows_the_settings_and_never_a_secret() {
        let plugin = ConfigHash::of(&toml::Table::new());
        let a = instance_hash(&plugin, &json!({ "TOKEN": "<redacted>", "HOST": "a" }));
        assert_eq!(
            a,
            instance_hash(&plugin, &json!({ "HOST": "a", "TOKEN": "<redacted>" }))
        );
        assert_ne!(
            a,
            instance_hash(&plugin, &json!({ "TOKEN": "<redacted>", "HOST": "b" }))
        );
        let mut other = toml::Table::new();
        other.insert("command".to_owned(), "x".into());
        assert_ne!(
            a,
            instance_hash(
                &ConfigHash::of(&other),
                &json!({ "TOKEN": "<redacted>", "HOST": "a" })
            )
        );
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
}
