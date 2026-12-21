//! Loading whole configurations from temporary data roots.

use std::path::{Path, PathBuf};
use std::time::Duration;

use doozers_store::JournalMode;
use doozers_types::UserId;
use tempfile::TempDir;

use super::*;

fn agent_id(name: &str) -> AgentId {
    AgentId::new(name).unwrap()
}

/// The smallest valid `doozers.toml`.
const MINIMAL: &str = "[owner]\nidentities = [\"web:owner\"]\n";

/// A temporary data root.
struct Home {
    dir: TempDir,
    root: DataRoot,
}

impl Home {
    fn new(doozers_toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        let home = Self { dir, root };
        home.write("doozers.toml", doozers_toml);
        home
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, contents: &str) -> &Self {
        let path = self.path(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, contents).unwrap();
        self
    }

    fn agent(&self, name: &str, agent_toml: &str) -> &Self {
        self.write(&format!("agents/{name}/agent.toml"), agent_toml)
    }

    /// Loads with the v1 built-ins and [`test_env`] as the environment.
    fn load(&self) -> Result<Config, ConfigError> {
        Config::load_with(
            &self.root,
            &LoadOptions {
                env: &test_env,
                ..LoadOptions::default()
            },
        )
    }

    /// Writes `secrets.toml` with `mode`.
    fn secrets(&self, contents: &str, mode: u32) -> &Self {
        self.write("secrets.toml", contents);
        std::fs::set_permissions(
            self.path("secrets.toml"),
            std::os::unix::fs::PermissionsExt::from_mode(mode),
        )
        .unwrap();
        self
    }

    fn load_ok(&self) -> Config {
        self.load().unwrap_or_else(|e| panic!("{e}"))
    }

    /// [`load_ok`](Self::load_ok), with each stdio `[toolset.<name>]` table running as the
    /// instance of the same name, as the toolset host makes it run.
    fn load_running(&self) -> Config {
        let mut config = self.load_ok();
        test_toolsets::run_plugins(&mut config);
        config
    }
}

/// The environment tests load with: only `GITHUB_TOKEN` is set.
fn test_env(name: &str) -> Option<std::ffi::OsString> {
    (name == "GITHUB_TOKEN").then(|| "env-github-token".into())
}

/// Asserts that loading fails in `file` (relative to the root) at `key` with a reason containing
/// `reason`.
#[track_caller]
fn assert_error(home: &Home, file: &str, key: &str, reason: &str) {
    let err = home
        .load()
        .expect_err("the configuration should be invalid");
    let shown = err.to_string();
    assert_eq!(err.file, home.path(file), "{shown}");
    assert_eq!(err.key.to_string(), key, "{shown}");
    assert!(
        err.reason.contains(reason),
        "{shown}\nexpected reason: {reason}"
    );
    // The display starts with the file, and names the key.
    assert!(
        shown.starts_with(&home.path(file).display().to_string()),
        "{shown}"
    );
    assert!(
        shown.contains(&format!(": {key}: ")) || key.is_empty(),
        "{shown}"
    );
}

#[test]
fn minimal_config_gets_defaults() {
    let config = Home::new(MINIMAL).load_ok();
    assert_eq!(config.core.http_listen, DEFAULT_HTTP_LISTEN);
    assert_eq!(config.core.http_listen.to_string(), "127.0.0.1:8080");
    // `[owner]` is kept as written for the one-time import, which validates it.
    assert_eq!(
        config.legacy_owner.as_ref().unwrap()["identities"][0].as_str(),
        Some("web:owner")
    );
    assert!(config.providers.is_empty());
    assert!(config.channels.is_empty());
    assert!(config.toolsets.is_empty());
    assert!(config.legacy_routes.is_empty());
    assert!(config.unknown_keys.is_empty());
    assert!(config.agents.is_empty());
}

#[test]
fn missing_doozers_toml_is_an_error() {
    let home = Home::new(MINIMAL);
    std::fs::remove_file(home.path("doozers.toml")).unwrap();
    assert_error(&home, "doozers.toml", "", "not found");
}

#[test]
fn invalid_utf8_is_an_error_with_a_position() {
    let home = Home::new(MINIMAL);
    std::fs::write(
        home.path("doozers.toml"),
        b"[owner]\nidentities = [\"\xff\"]\n",
    )
    .unwrap();
    let err = home.load().unwrap_err();
    assert!(err.reason.contains("UTF-8"), "{err}");
    assert_eq!(
        err.position,
        Some(Position {
            line: 2,
            column: 16
        })
    );
}

#[test]
fn syntax_errors_have_a_position() {
    let home = Home::new("[owner]\nidentities = [\"web:owner\"\n");
    let err = home.load().unwrap_err();
    assert!(err.reason.starts_with("invalid TOML"), "{err}");
    assert_eq!(err.position.map(|p| p.line), Some(2), "{err}");
}

#[test]
fn type_errors_have_a_key_path_and_position() {
    let home = Home::new(&format!("{MINIMAL}[core]\nhttp_listen = 8080\n"));
    assert_error(&home, "doozers.toml", "core.http_listen", "invalid type");
    let err = home.load().unwrap_err();
    assert_eq!(
        err.position,
        Some(Position {
            line: 4,
            column: 15
        }),
        "{err}"
    );
}

#[test]
fn a_leftover_retired_instances_key_is_an_unknown_key() {
    let config = Home::new(&format!(
        "{MINIMAL}[core]\nretired_instances = [\"old-irc\", \"web\"]\n[channel.web]\n"
    ))
    .load_ok();
    assert_eq!(unknown_keys(&config), ["core.retired_instances"]);
    assert_eq!(
        config.unknown_keys[0].to_string(),
        format!(
            "{}:{}:1: unknown key `core.retired_instances` (ignored)",
            config.unknown_keys[0].file.display(),
            config.unknown_keys[0].position.unwrap().line,
        )
    );
    // Whatever its value, it is ignored.
    let config = Home::new(&format!(
        "{MINIMAL}[core]\nretired_instances = 5\n[channel.web]\n"
    ))
    .load_ok();
    assert_eq!(unknown_keys(&config), ["core.retired_instances"]);
}

#[test]
fn the_journal_mode_defaults_to_wal_and_accepts_the_four_safe_modes_in_any_case() {
    assert_eq!(
        Home::new(MINIMAL).load_ok().core.journal_mode,
        JournalMode::Wal
    );
    for (text, mode) in [
        ("wal", JournalMode::Wal),
        ("delete", JournalMode::Delete),
        ("truncate", JournalMode::Truncate),
        ("persist", JournalMode::Persist),
        ("WAL", JournalMode::Wal),
        ("Delete", JournalMode::Delete),
        ("TRUNCATE", JournalMode::Truncate),
        ("pErSiSt", JournalMode::Persist),
    ] {
        let home = Home::new(&format!("{MINIMAL}[core]\njournal_mode = \"{text}\"\n"));
        assert_eq!(home.load_ok().core.journal_mode, mode, "{text}");
    }
}

#[test]
fn the_secret_key_file_defaults_to_the_data_root_and_resolves_relative_paths_there() {
    let home = Home::new(MINIMAL);
    assert_eq!(home.load_ok().core.secret_key_file, home.path("secret.key"));
    for (value, expected) in [
        (
            "/run/secrets/doozers_key",
            PathBuf::from("/run/secrets/doozers_key"),
        ),
        ("keys/doozers.key", home.path("keys/doozers.key")),
    ] {
        home.write(
            "doozers.toml",
            &format!("{MINIMAL}[core]\nsecret_key_file = {value:?}\n"),
        );
        assert_eq!(home.load_ok().core.secret_key_file, expected, "{value}");
    }
    home.write(
        "doozers.toml",
        &format!("{MINIMAL}[core]\nsecret_key_file = \"\"\n"),
    );
    assert_error(
        &home,
        "doozers.toml",
        "core.secret_key_file",
        "must not be empty",
    );
}

#[test]
fn the_default_time_zone_is_unset_unless_core_names_a_known_one() {
    let home = Home::new(MINIMAL);
    assert!(home.load_ok().core.timezone.is_none());
    home.write(
        "doozers.toml",
        &format!("{MINIMAL}[core]\ntimezone = \"Europe/London\"\n"),
    );
    assert_eq!(
        home.load_ok().core.timezone.unwrap().iana_name(),
        Some("Europe/London")
    );
    home.write(
        "doozers.toml",
        &format!("{MINIMAL}[core]\ntimezone = \"Nowhere\"\n"),
    );
    assert_error(&home, "doozers.toml", "core.timezone", "unknown time zone");
}

#[test]
fn user_networks_are_empty_unless_core_lists_ip_ranges() {
    let home = Home::new(MINIMAL);
    let config = home.load_ok();
    assert!(config.core.user_networks.is_empty());
    assert!(config.core.user_addresses().is_restricted());
    assert!(
        !config
            .core
            .user_addresses()
            .allows("10.0.0.1".parse().unwrap())
    );

    home.write(
        "doozers.toml",
        &format!(
            "{MINIMAL}[core]\nuser_networks = [\"10.20.0.0/16\", \"fd00::/8\", \"192.168.1.7\"]\n"
        ),
    );
    let config = home.load_ok();
    let networks: Vec<String> = config
        .core
        .user_networks
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(networks, ["10.20.0.0/16", "fd00::/8", "192.168.1.7/32"]);
    let addresses = config.core.user_addresses();
    assert!(addresses.allows("10.20.3.4".parse().unwrap()));
    assert!(addresses.allows("fd12::1".parse().unwrap()));
    assert!(!addresses.allows("10.21.0.1".parse().unwrap()));
    assert!(!addresses.allows("127.0.0.1".parse().unwrap()));
    // An instance's owner picks the policy: none for a global instance.
    let owner = doozers_types::UserId::new("alice").unwrap();
    assert_eq!(config.core.addresses_for(Some(&owner)), addresses);
    let global = config.core.addresses_for(None);
    assert!(!global.is_restricted());
    assert!(global.allows("10.21.0.1".parse().unwrap()));

    home.write(
        "doozers.toml",
        &format!("{MINIMAL}[core]\nuser_networks = [\"10.0.0.0/8\", \"10.0.0.0/33\"]\n"),
    );
    assert_error(
        &home,
        "doozers.toml",
        "core.user_networks[1]",
        "is not an IP range",
    );
    home.write(
        "doozers.toml",
        &format!("{MINIMAL}[core]\nuser_networks = [\"my-lan\"]\n"),
    );
    assert_error(
        &home,
        "doozers.toml",
        "core.user_networks[0]",
        "is not an IP range",
    );
}

#[test]
fn no_grant_may_reach_a_secret_key_file_outside_the_data_root() {
    let outside = tempfile::tempdir().unwrap();
    let key_dir = outside.path().join("credentials");
    let home = Home::new(&format!(
        "{MINIMAL}[core]\nsecret_key_file = {:?}\n\
         [toolset.t]\ncommand = \"/x\"\nsandbox = {{ read = [{:?}] }}\n",
        key_dir.join("doozers.key"),
        key_dir,
    ));
    assert_error(
        &home,
        "doozers.toml",
        "toolset.t.sandbox.read[0]",
        "overlaps the secret store's key file",
    );
}

#[test]
fn journal_modes_that_risk_corruption_or_do_not_exist_are_refused() {
    for (value, reason) in [
        ("\"memory\"", "can corrupt the database or lose data"),
        ("\"OFF\"", "can corrupt the database or lose data"),
        ("\"wal2\"", "unknown journal mode"),
        ("\"\"", "unknown journal mode"),
        ("true", "invalid type"),
    ] {
        let home = Home::new(&format!("{MINIMAL}[core]\njournal_mode = {value}\n"));
        assert_error(&home, "doozers.toml", "core.journal_mode", reason);
    }
    // The refusal names the way forward.
    let home = Home::new(&format!("{MINIMAL}[core]\njournal_mode = \"memory\"\n"));
    let reason = home.load().unwrap_err().reason;
    for allowed in ["wal", "delete", "truncate", "persist"] {
        assert!(reason.contains(&format!("\"{allowed}\"")), "{reason}");
    }
}

#[test]
fn errors_found_after_parsing_have_positions() {
    let pos = |line, column| Some(Position { line, column });
    // A key that's present: its position.
    let home = Home::new("[core]\n  journal_mode = \"nope\"\n");
    let err = home.load().unwrap_err();
    assert_eq!(err.key.to_string(), "core.journal_mode");
    assert_eq!(err.position, pos(2, 3), "{err}");
    // In agent.toml too.
    let home = with_provider();
    home.agent(
        "jeeves",
        "models = [\"anthropic/m\"]\n[[jobs]]\nid = \"j\"\ncron = \"0 8 * *\"\nprompt = \"p\"\n",
    );
    let err = home.load().unwrap_err();
    assert_eq!(err.key.to_string(), "jobs[0].cron");
    assert_eq!(err.position, pos(4, 1), "{err}");
}

/// The unknown keys of a loaded configuration, as key paths, sorted.
fn unknown_keys(config: &Config) -> Vec<String> {
    let mut keys: Vec<String> = config
        .unknown_keys
        .iter()
        .map(|k| k.key.to_string())
        .collect();
    keys.sort();
    keys
}

#[test]
fn unknown_keys_are_ignored_and_reported_at_every_depth() {
    let home = Home::new(
        r#"typo = 1
[cores]
x = { y = 1 }
[owner]
identities = ["web:owner"]
nmae = "me"
[core]
http = "127.0.0.1:1"
[provider.anthropic]
api_key = "x"
[channel.irc]
foo = 1
[channel.x]
component = "irc"
address = "https://x"
auth = { bearer = "t", bearr = "u" }
[channel.y]
component = "irc"
address = "https://y"
auth = { oauth = { token_url = "https://t", client_id = "c", client_secret = "s", scope = [] } }
[toolset.files]
command = "/x"
config = {}
max_blob = 5
sandbox = { read = ["/r"] }
[toolset.remote]
url = "https://z"
auth = { bearer = "t", other = { deep = 1 } }
[[routes]]
channel = "x"
bogus = true
"#,
    );
    let config = home.load_running();
    // Each unknown key once, at its full path; nothing inside an unknown table, nothing inside an
    // ignored toolset table (one with `url`), and nothing for the keys of `[owner]` or a
    // `[[routes]]` rule, which the one-time imports handle.
    assert_eq!(
        unknown_keys(&config),
        [
            "channel.irc.foo",
            "channel.x.auth.bearr",
            "channel.y.auth.oauth.scope",
            "core.http",
            "cores",
            "provider.anthropic.api_key",
            "toolset.files.config",
            "toolset.files.max_blob",
            "typo",
        ]
    );
    // Listed in file order.
    let lines: Vec<usize> = config
        .unknown_keys
        .iter()
        .map(|k| k.position.unwrap().line)
        .collect();
    assert!(lines.is_sorted(), "{lines:?}");
    assert_eq!(config.legacy_routes.len(), 1);
    // What is recognized loads as usual.
    assert!(config.legacy_owner.is_some());
    assert!(matches!(
        &config.toolsets["files"].transport,
        ToolsetTransport::Stdio(stdio) if stdio.command == "/x"
    ));

    let typo = config
        .unknown_keys
        .iter()
        .find(|k| k.key.to_string() == "typo")
        .unwrap();
    assert_eq!(typo.file, home.path("doozers.toml"));
    assert_eq!(typo.position, Some(Position { line: 1, column: 1 }));
    assert_eq!(
        typo.to_string(),
        format!(
            "{}:1:1: unknown key `typo` (ignored)",
            home.path("doozers.toml").display()
        )
    );
}

#[test]
fn a_known_key_with_the_wrong_type_still_fails_whatever_else_is_wrong() {
    // Each case holds a typo before and after the wrong-typed key: the error wins.
    let cases = [
        (
            "typo = 1\n[core]\nhttp_listen = 5\nhttp_listn = 2",
            "core.http_listen",
            "invalid type",
        ),
        (
            "[core]\njournal_mode = true\nx = 1",
            "core.journal_mode",
            "invalid type",
        ),
        (
            "[provider.anthropic]\nx = 1\ncomponent = 5",
            "provider.anthropic.component",
            "invalid type",
        ),
        (
            "[provider]\nanthropic = 5",
            "provider.anthropic",
            "invalid type",
        ),
        (
            "[[provider.anthropic]]\nx = 1",
            "provider.anthropic[0]",
            "invalid type",
        ),
        (
            "[channel.web]\nx = 1\ninsecure = \"no\"",
            "channel.web.insecure",
            "invalid type",
        ),
        (
            "[channel.x]\nmax_blob = [1]\nx = 1",
            "channel.x.max_blob",
            "invalid type",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nx = 1\nparallel = \"yes\"",
            "toolset.t.parallel",
            "invalid type",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nargs = [\"a\", 1]\nx = 1",
            "toolset.t.args[1]",
            "invalid type",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nskills = \"/s\"\nx = 1",
            "toolset.t.skills",
            "invalid type",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nx = 1\nsandbox = { read = \"/r\" }",
            "toolset.t.sandbox.read",
            "invalid type",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nsandbox = { network = 5 }",
            "toolset.t.sandbox.network",
            "true, false, or a list",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nsandbox = { min_abi = \"1\" }",
            "toolset.t.sandbox.min_abi",
            "invalid type",
        ),
        (
            "[toolset.t]\nx = 1\ncommand = \"/x\"\nunsandboxed = \"yes\"",
            "toolset.t.unsandboxed",
            "invalid type",
        ),
        (
            "[toolset.t]\ncommand = 5\nx = 1",
            "toolset.t.command",
            "invalid type",
        ),
        (
            "[[toolset.t.sandbox]]\nx = 1",
            "toolset.t.sandbox[0]",
            "invalid type",
        ),
        (
            "typo = 1\nroutes = \"all\"\n[owner]\nidentities = [\"web:owner\"]",
            "routes",
            "invalid type",
        ),
    ];
    for (toml, key, reason) in cases {
        // `[owner]` is in the minimal file; a case that sets it itself replaces it.
        let source = if toml.contains("owner]") {
            toml.to_owned()
        } else {
            format!("{MINIMAL}{toml}\n")
        };
        let home = Home::new(&source);
        assert_error(&home, "doozers.toml", key, reason);
        let err = home.load().unwrap_err();
        assert!(err.position.is_some(), "{err}");
    }
}

#[test]
fn a_misspelled_sandbox_key_is_ignored_and_reported() {
    let home = Home::new(&format!(
        "{MINIMAL}[channel.irc]\nsandbox = {{ netwrok = false }}\n\
         [toolset.t]\ncommand = \"/x\"\nsandbox = {{ read = [\"/r\"], rite = [], min_ab = 3 }}\n"
    ));
    let config = home.load_ok();
    assert_eq!(
        unknown_keys(&config),
        [
            "channel.irc.sandbox.netwrok",
            "toolset.t.sandbox.min_ab",
            "toolset.t.sandbox.rite",
        ]
    );
    assert!(config.unknown_keys.iter().all(|k| k.position.is_some()));
}

#[test]
fn unknown_keys_are_ignored_but_config_tables_still_take_anything() {
    let home = Home::new(&format!(
        "{MINIMAL}[channel.irc]\nconfig = {{ anything = {{ at = [\"all\", 1] }} }}\n"
    ));
    let config = home.load_ok();
    assert!(config.unknown_keys.is_empty());
    let irc = &config.channels["irc"];
    assert_eq!(irc.config.to_json()["anything"]["at"][1], 1);
}

#[test]
fn instance_names_and_components() {
    let cases = [
        (
            "[channel.irc_libera]",
            "channel.irc_libera",
            "letters, digits, and `-`",
        ),
        (
            "[channel.\"a b\"]",
            "channel.\"a b\"",
            "letters, digits, and `-`",
        ),
        (
            "[channel.irc]\ncomponent = \"irc.v2\"",
            "channel.irc.component",
            "invalid component name",
        ),
        (
            "[provider.x]\ncomponent = \"\"",
            "provider.x.component",
            "invalid component name",
        ),
        (
            "[provider.Ollama]\ncomponent = \"openai\"\n[provider.ollama]\ncomponent = \"openai\"",
            "provider.ollama",
            "provider names must be unique, ignoring case, and `[provider.Ollama]` also uses \
             \"ollama\"",
        ),
        (
            "[toolset.Github]\ncommand = \"/x\"\n[toolset.github]\ncommand = \"/x\"",
            "toolset.github",
            "toolset names must be unique, ignoring case, and `[toolset.Github]` also uses \
             \"github\"",
        ),
        (
            "[channel.IRC]\n[channel.irc]",
            "channel.irc",
            "channel names must be unique, ignoring case, and `[channel.IRC]` also uses \"irc\"",
        ),
    ];
    for (toml, key, reason) in cases {
        let home = Home::new(&format!("{MINIMAL}{toml}\n"));
        assert_error(&home, "doozers.toml", key, reason);
    }
}

#[test]
fn providers_are_built_in() {
    let config = Home::new(&format!(
        "{MINIMAL}[provider.anthropic]\n\
         [provider.openrouter]\ncomponent = \"openai\"\n\
         config = {{ base_url = \"https://openrouter.ai/api/v1\" }}\n"
    ))
    .load_ok();
    let anthropic = &config.providers["anthropic"];
    assert_eq!(anthropic.component, "anthropic");
    assert_eq!(anthropic.config.to_json(), serde_json::json!({}));
    let openrouter = &config.providers["openrouter"];
    assert_eq!(openrouter.component, "openai");
    assert_eq!(
        openrouter.config.to_json()["base_url"],
        "https://openrouter.ai/api/v1"
    );

    // With other built-ins, the same name is a plugin.
    let home = Home::new(&format!("{MINIMAL}[provider.anthropic]\n"));
    let builtins = Builtins {
        providers: &["openai"],
        channels: &[],
    };
    let options = LoadOptions {
        builtins,
        ..LoadOptions::default()
    };
    let config = Config::load_with(&home.root, &options).unwrap();
    assert!(matches!(
        &config.providers["anthropic"].runtime,
        ProviderRuntime::Plugin(launch) if launch.binary == "doozers-provider-anthropic"
    ));
}

#[test]
fn a_provider_table_of_another_component_is_a_plugin_that_is_launched_or_remote() {
    let config = Home::new(&format!(
        "{MINIMAL}[provider.ollama]\n\
         [provider.cloud]\ncomponent = \"gateway\"\naddress = \"https://models.example.com:7443\"\n\
         deadline = \"90s\"\nconcurrency = 4\n\
         [provider.sealed]\nunsandboxed = true\n"
    ))
    .load_ok();

    let ollama = &config.providers["ollama"];
    assert_eq!(ollama.component, "ollama");
    let ProviderRuntime::Plugin(launch) = &ollama.runtime else {
        panic!("{:?}", ollama.runtime);
    };
    assert_eq!(launch.binary, "doozers-provider-ollama");
    assert!(!launch.sandbox.unsandboxed);
    assert_eq!(ollama.deadline, DEFAULT_COMPLETE_DEADLINE);
    assert_eq!(ollama.concurrency, DEFAULT_COMPLETE_CONCURRENCY);
    assert_eq!(ollama.config.to_json(), serde_json::json!({}));

    let cloud = &config.providers["cloud"];
    assert_eq!(cloud.component, "gateway");
    let ProviderRuntime::Remote(remote) = &cloud.runtime else {
        panic!("{:?}", cloud.runtime);
    };
    assert_eq!(remote.url.as_str(), "https://models.example.com:7443/");
    assert_eq!(cloud.deadline, Duration::from_secs(90));
    assert_eq!(cloud.concurrency, 4);

    let ProviderRuntime::Plugin(sealed) = &config.providers["sealed"].runtime else {
        panic!("not a launched plugin");
    };
    assert!(sealed.sandbox.unsandboxed);

    // The plugins list says where each runs.
    let found: Vec<_> = config
        .plugins()
        .into_iter()
        .filter(|plugin| plugin.kind == Kind::Provider)
        .map(|plugin| (plugin.name.to_string(), plugin.location))
        .collect();
    assert!(found.contains(&(
        "ollama".to_owned(),
        PluginLocation::Binary("doozers-provider-ollama".to_owned())
    )));
    assert!(found.contains(&(
        "cloud".to_owned(),
        PluginLocation::Remote("https://models.example.com:7443".parse().unwrap())
    )));
}

#[test]
fn a_provider_table_refuses_the_keys_its_shape_can_not_have() {
    let cases = [
        // A plugin's instances are in the database, and a remote one's credentials in the web UI.
        (
            "[provider.ollama]\nconfig = { x = 1 }",
            "provider.ollama.config",
            "not allowed on a provider plugin",
        ),
        (
            "[provider.cloud]\naddress = \"https://m.example.com\"\nconfig = {}",
            "provider.cloud.config",
            "not allowed on a provider plugin",
        ),
        (
            "[provider.cloud]\naddress = \"https://m.example.com\"\nauth = { bearer = \"x\" }",
            "provider.cloud.auth",
            "sets the credentials",
        ),
        (
            "[provider.cloud]\naddress = \"https://m.example.com\"\nunsandboxed = true",
            "provider.cloud.unsandboxed",
            "not allowed on a remote provider",
        ),
        (
            "[provider.cloud]\naddress = \"https://m.example.com\"\nsandbox = { network = true }",
            "provider.cloud.sandbox",
            "not allowed on a remote provider",
        ),
        (
            "[provider.ollama]\ninsecure = true",
            "provider.ollama.insecure",
            "not allowed without `address`",
        ),
        (
            "[provider.ollama]\ndeadline = \"0s\"",
            "provider.ollama.deadline",
            "longer than 0s",
        ),
        (
            "[provider.ollama]\nconcurrency = 0",
            "provider.ollama.concurrency",
            "at least 1",
        ),
        // The limits and the places are a plugin's.
        (
            "[provider.anthropic]\ndeadline = \"1m\"",
            "provider.anthropic.deadline",
            "not allowed on a built-in provider",
        ),
        (
            "[provider.anthropic]\naddress = \"https://m.example.com\"",
            "provider.anthropic.address",
            "not allowed on a built-in provider",
        ),
        (
            "[provider.anthropic]\nunsandboxed = true",
            "provider.anthropic.unsandboxed",
            "not allowed on a built-in provider",
        ),
    ];
    for (toml, key, reason) in cases {
        let home = Home::new(&format!("{MINIMAL}{toml}\n"));
        assert_error(&home, "doozers.toml", key, reason);
    }
}

#[test]
fn a_provider_a_channel_and_a_toolset_may_share_a_name_and_keep_their_own_state() {
    let toml = |channel_grant: &str, toolset_grant: &str| {
        format!(
            "{MINIMAL}[provider.aperture]\ncomponent = \"openai\"\n\
             [channel.aperture]\ncomponent = \"irc\"\nsandbox = {{ write = [{channel_grant}] }}\n\
             [toolset.aperture]\ncommand = \"/x\"\nsandbox = {{ write = [{toolset_grant}] }}\n"
        )
    };
    let home = Home::new(MINIMAL);
    let dir = |kind| home.root.plugin_data_dir(kind, "aperture").unwrap();
    let (channel_dir, toolset_dir) = (dir(Kind::Channel), dir(Kind::Toolset));
    assert_ne!(channel_dir, toolset_dir);
    assert_ne!(
        home.root.pid_file(Kind::Channel, "aperture").unwrap(),
        home.root.pid_file(Kind::Toolset, "aperture").unwrap()
    );

    // All three load, each as its own kind.
    home.write(
        "doozers.toml",
        &toml(&format!("{channel_dir:?}"), &format!("{toolset_dir:?}")),
    );
    let config = home.load_running();
    assert_eq!(config.providers["aperture"].component, "openai");
    assert_eq!(config.channels["aperture"].component, "irc");
    assert_eq!(config.toolsets["aperture"].name.as_str(), "aperture");

    // An instance's own data directory is the one of its kind: the other kind's is not its own.
    home.write(
        "doozers.toml",
        &toml(&format!("{toolset_dir:?}"), &format!("{toolset_dir:?}")),
    );
    assert_error(
        &home,
        "doozers.toml",
        "channel.aperture.sandbox.write[0]",
        "overlaps the data root",
    );
    home.write(
        "doozers.toml",
        &toml(&format!("{channel_dir:?}"), &format!("{channel_dir:?}")),
    );
    assert_error(
        &home,
        "doozers.toml",
        "toolset.aperture.sandbox.write[0]",
        "overlaps the data root",
    );
}

#[test]
fn channels() {
    let config = Home::new(&format!(
        "{MINIMAL}[channel.web]\n\
         [channel.libera]\ncomponent = \"irc\"\nmax_blob = \"10 MiB\"\nunsandboxed = true\n\
         deadline = \"30s\"\nconcurrency = 4\n\
         config = {{ server = \"irc.libera.chat:6697\" }}\n\
         [channel.irc]\n\
         [channel.mail]\ncomponent = \"email\"\naddress = \"https://mail.example.com:7443\"\n\
         [channel.local]\ncomponent = \"irc\"\naddress = \"http://127.0.0.1:7000\"\n\
         [channel.lan]\ncomponent = \"irc\"\naddress = \"http://10.0.0.2:7000\"\ninsecure = true\n"
    ))
    .load_ok();

    let web = &config.channels["web"];
    assert_eq!(web.component, "web");
    assert!(matches!(web.runtime, ChannelRuntime::BuiltIn));

    let libera = &config.channels["libera"];
    assert_eq!(libera.component, "irc");
    assert_eq!(libera.max_blob, 10 << 20);
    assert_eq!(libera.deadline, Duration::from_secs(30));
    assert_eq!(libera.concurrency, 4);
    let ChannelRuntime::Plugin(launch) = &libera.runtime else {
        panic!("{:?}", libera.runtime)
    };
    assert_eq!(launch.binary, "doozers-channel-irc");
    assert!(launch.sandbox.unsandboxed);

    let irc = &config.channels["irc"];
    assert_eq!(irc.max_blob, DEFAULT_MAX_BLOB);
    assert_eq!(irc.deadline, DEFAULT_SEND_DEADLINE);
    assert_eq!(irc.concurrency, DEFAULT_SEND_CONCURRENCY);
    let ChannelRuntime::Plugin(launch) = &irc.runtime else {
        panic!("{:?}", irc.runtime)
    };
    assert_eq!(launch.binary, "doozers-channel-irc");
    assert!(!launch.sandbox.unsandboxed);

    let mail = &config.channels["mail"];
    assert_eq!(mail.component, "email");
    let ChannelRuntime::Remote(remote) = &mail.runtime else {
        panic!("{:?}", mail.runtime)
    };
    assert_eq!(remote.url.as_str(), "https://mail.example.com:7443/");
    assert!(!remote.insecure);
    assert!(matches!(
        &config.channels["local"].runtime,
        ChannelRuntime::Remote(_)
    ));
    let ChannelRuntime::Remote(lan) = &config.channels["lan"].runtime else {
        panic!()
    };
    assert!(lan.insecure);
}

#[test]
fn plugins_are_the_built_ins_and_the_tables() {
    let home = Home::new(&format!(
        "{MINIMAL}\
         [provider.ollama]\ncomponent = \"openai\"\n\
         [channel.libera]\ncomponent = \"irc\"\nunsandboxed = true\n\
         [channel.mail]\ncomponent = \"email\"\naddress = \"https://mail.example.com:7443\"\n\
         [environment.docker]\n\
         [toolset.files]\ncommand = \"/usr/bin/files\"\n"
    ));
    let plugins = home.load_ok().plugins();
    let found: Vec<(Kind, &str, &str, PluginSource, PluginLocation)> = plugins
        .iter()
        .map(|p| {
            (
                p.kind,
                p.name.as_str(),
                p.component.as_str(),
                p.source,
                p.location.clone(),
            )
        })
        .collect();
    let url = |text: &str| PluginLocation::Remote(text.parse().unwrap());
    let binary = |text: &str| PluginLocation::Binary(text.to_owned());
    use PluginSource::{BuiltIn as Built, Table};
    // Built-ins need no table. A table reuses a built-in under another name, or defines a plugin
    // that is a binary, a stdio server, or a remote plugin. A stored toolset is no plugin.
    assert_eq!(
        found,
        [
            (
                Kind::Provider,
                "anthropic",
                "anthropic",
                Built,
                PluginLocation::BuiltIn
            ),
            (
                Kind::Provider,
                "ollama",
                "openai",
                Table,
                PluginLocation::BuiltIn
            ),
            (
                Kind::Provider,
                "openai",
                "openai",
                Built,
                PluginLocation::BuiltIn
            ),
            (
                Kind::Channel,
                "libera",
                "irc",
                Table,
                binary("doozers-channel-irc")
            ),
            (
                Kind::Channel,
                "mail",
                "email",
                Table,
                url("https://mail.example.com:7443/")
            ),
            (Kind::Channel, "web", "web", Built, PluginLocation::BuiltIn),
            (
                Kind::Toolset,
                "files",
                "/usr/bin/files",
                Table,
                PluginLocation::Command("/usr/bin/files".into())
            ),
            (Kind::Toolset, "mcp", "mcp", Built, PluginLocation::BuiltIn),
            (
                Kind::Environment,
                "docker",
                "docker",
                Table,
                binary("doozers-environment-docker")
            ),
        ]
    );
    assert!(plugins.iter().filter(|p| p.is_remote()).count() == 1);

    // A table named like a built-in replaces its entry, and a build without a built-in lacks it.
    let home = Home::new(&format!("{MINIMAL}[provider.anthropic]\n[channel.web]\n"));
    let config = home.load_ok();
    let sources: Vec<_> = config
        .plugins()
        .into_iter()
        .filter(|p| matches!(p.name.as_str(), "anthropic" | "web"))
        .map(|p| (p.name.to_string(), p.source))
        .collect();
    assert_eq!(
        sources,
        [("anthropic".to_owned(), Table), ("web".to_owned(), Table)]
    );
}

#[test]
fn channel_rules() {
    let cases = [
        (
            "[channel.web]\naddress = \"https://x\"",
            "channel.web.address",
            "built-in",
        ),
        (
            "[channel.web]\nmax_blob = 1",
            "channel.web.max_blob",
            "built-in",
        ),
        (
            "[channel.web]\nunsandboxed = true",
            "channel.web.unsandboxed",
            "built-in",
        ),
        (
            "[channel.web]\ndeadline = \"1m\"",
            "channel.web.deadline",
            "built-in",
        ),
        (
            "[channel.web]\nconcurrency = 2",
            "channel.web.concurrency",
            "built-in",
        ),
        (
            "[channel.irc]\ndeadline = \"0s\"",
            "channel.irc.deadline",
            "longer than 0s",
        ),
        (
            "[channel.irc]\nconcurrency = 0",
            "channel.irc.concurrency",
            "at least 1",
        ),
        (
            "[channel.web]\ninsecure = true",
            "channel.web.insecure",
            "built-in",
        ),
        (
            "[channel.irc]\ninsecure = true",
            "channel.irc.insecure",
            "without `address`",
        ),
        (
            "[channel.irc]\naddress = \"https://x\"\nunsandboxed = true",
            "channel.irc.unsandboxed",
            "remote channel",
        ),
        (
            "[channel.irc]\naddress = \"http://irc.example.com\"",
            "channel.irc.address",
            "insecure = true",
        ),
        (
            "[channel.irc]\naddress = \"irc.example.com:7000\"",
            "channel.irc.address",
            "http or https",
        ),
        (
            "[channel.irc]\nmax_blob = 0",
            "channel.irc.max_blob",
            "more than 0",
        ),
        (
            "[channel.irc]\nmax_blob = \"50MB\"",
            "channel.irc.max_blob",
            "invalid size",
        ),
        (
            "[channel.irc]\nmax_blob = -5",
            "channel.irc.max_blob",
            "negative",
        ),
        (
            "[channel.irc]\nconfig = { x = nan }",
            "channel.irc.config.x",
            "NaN",
        ),
        (
            "[channel.irc]\nconfig = 5",
            "channel.irc.config",
            "must be a table, not integer",
        ),
    ];
    for (toml, key, reason) in cases {
        let home = Home::new(&format!("{MINIMAL}{toml}\n"));
        assert_error(&home, "doozers.toml", key, reason);
    }
}

#[test]
fn toolsets() {
    let config = Home::new(&format!(
        "{MINIMAL}[toolset.files]\ncommand = \"/opt/homebrew/bin/mcp-server-filesystem\"\n\
         args = [\"/Users/me/Documents\"]\nidle_stop = \"30m\"\nskills = [\"/opt/skills\"]\n\
         [toolset.fetch]\ncommand = \"uvx\"\ndeadline = \"2m\"\nparallel = true\n"
    ))
    .load_running();

    let files = &config.toolsets["files"];
    assert_eq!(files.deadline, DEFAULT_TOOL_DEADLINE);
    assert!(!files.parallel);
    assert_eq!(files.skills, [PathBuf::from("/opt/skills")]);
    let ToolsetTransport::Stdio(stdio) = &files.transport else {
        panic!("{:?}", files.transport)
    };
    assert_eq!(stdio.command, "/opt/homebrew/bin/mcp-server-filesystem");
    assert_eq!(stdio.args, ["/Users/me/Documents"]);
    assert_eq!(stdio.idle_stop, Some(Duration::from_secs(1800)));

    let fetch = &config.toolsets["fetch"];
    assert_eq!(fetch.deadline, Duration::from_secs(120));
    assert!(fetch.parallel);
    let ToolsetTransport::Stdio(stdio) = &fetch.transport else {
        panic!("{:?}", fetch.transport)
    };
    assert_eq!(stdio.command, "uvx");
    assert!(config.ignored_toolset_tables().is_empty());
}

#[test]
fn a_toolset_without_command_is_refused() {
    for table in ["", "parallel = true\nargs = [\"--stdio\"]"] {
        let home = Home::new(&format!("{MINIMAL}[toolset.shell]\n{table}\n"));
        assert_error(&home, "doozers.toml", "toolset.shell", "missing `command`");
    }
}

#[test]
fn a_toolset_with_component_is_refused_with_the_program_to_set_instead() {
    // The hint names the program the table ran before: `component`, else the toolset's name.
    for (table, program) in [
        ("component = \"sh\"", "\"doozers-toolset-sh\""),
        (
            "command = \"/bin/sh\"\ncomponent = 5",
            "\"doozers-toolset-shell\"",
        ),
    ] {
        let home = Home::new(&format!("{MINIMAL}[toolset.shell]\n{table}\n"));
        assert_error(
            &home,
            "doozers.toml",
            "toolset.shell.component",
            "a toolset has no component: set `command`",
        );
        assert_error(&home, "doozers.toml", "toolset.shell.component", program);
    }
}

#[test]
fn a_stdio_toolset_table_can_not_take_the_name_of_the_built_in_mcp_plugin() {
    // `mcp` is the plugin of every remote server, so a table of that name would run its program
    // for each of them.
    for name in ["mcp", "MCP"] {
        let home = Home::new(&format!(
            "{MINIMAL}[toolset.{name}]\ncommand = \"/bin/sh\"\n"
        ));
        assert_error(
            &home,
            "doozers.toml",
            &format!("toolset.{name}"),
            "rename the table",
        );
    }
}

#[test]
fn a_toolset_table_with_url_is_ignored_whatever_it_holds_and_reported() {
    // Remote toolsets are stored in the database. A table with `url` configures nothing: not
    // even a wrong type, an unknown key, a stdio key, or a name another toolset has stops
    // loading, and the name stays free for a stored toolset.
    let home = Home::new(&format!(
        "{MINIMAL}\
         [toolset.github]\nurl = \"https://api.githubcopilot.com/mcp/\"\n\
         auth = {{ bearer = {{ env = \"UNSET\" }} }}\nparallel = \"yes\"\ntypo = 1\n\
         [toolset.files]\ncommand = \"/x\"\n\
         [toolset.Files]\nurl = 5\ncommand = \"relative/x\"\n"
    ));
    let mut config = home.load_running();
    assert_eq!(
        config
            .toolsets
            .keys()
            .map(InstanceName::as_str)
            .collect::<Vec<_>>(),
        ["files"]
    );
    assert!(config.unknown_keys.is_empty(), "{:?}", config.unknown_keys);

    // Each ignored table, in file order, named in the warning `doozers serve` logs.
    let ignored = config.ignored_toolset_tables();
    let names: Vec<&str> = ignored.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["github", "Files"]);
    assert_eq!(ignored[0].file, home.path("doozers.toml"));
    assert_eq!(ignored[0].position.map(|p| p.line), Some(3));
    assert_eq!(
        ignored[0].to_string(),
        "doozers.toml: [toolset.github] is ignored: remote toolsets are managed in the web UI \
         (Admin → MCP servers) or with doozers toolset set"
    );

    // A stored toolset may take the name.
    test_toolsets::add_toolsets(
        &home.root,
        &mut config,
        [("github", "url = \"https://api.githubcopilot.com/mcp/\"\n")],
    );
    assert!(matches!(
        config.toolsets["github"].transport,
        ToolsetTransport::Http(_)
    ));
}

#[test]
fn toolset_rules() {
    // Each case is a stdio toolset: `command = "/x"` unless the case sets `command`.
    let cases = [
        ("insecure = true", "insecure", "without `url`"),
        ("command = \"bin/x\"", "command", "absolute path"),
        ("command = \"\"", "command", "not be empty"),
        ("deadline = \"5\"", "deadline", "invalid duration"),
        ("deadline = \"0s\"", "deadline", "longer than 0s"),
        ("idle_stop = \"0ms\"", "idle_stop", "longer than 0s"),
        (
            "env = { HOME = \"x\" }",
            "env.HOME",
            "HOME is set by Doozers",
        ),
        (
            "env = { PATH = \"x\" }",
            "env.PATH",
            "PATH is set by Doozers",
        ),
        (
            "env = { DOOZERS_PLUGIN_DATA = \"x\" }",
            "env.DOOZERS_PLUGIN_DATA",
            "is set by Doozers",
        ),
        (
            "skills = [\"/ok\", \"relative\"]",
            "skills[1]",
            "absolute path",
        ),
        ("parallel = \"yes\"", "parallel", "invalid type"),
    ];
    for (toml, key, reason) in cases {
        let command = if toml.starts_with("command") {
            ""
        } else {
            "command = \"/x\"\n"
        };
        let home = Home::new(&format!("{MINIMAL}[toolset.t]\n{command}{toml}\n"));
        assert_error(&home, "doozers.toml", &format!("toolset.t.{key}"), reason);
    }
}

const PROVIDER: &str = "[provider.anthropic]\n[provider.ollama]\ncomponent = \"openai\"\n";

fn with_provider() -> Home {
    Home::new(&format!("{MINIMAL}{PROVIDER}"))
}

#[test]
fn routes_in_doozers_toml_are_kept_as_written_for_the_import() {
    // The web UI owns routes: the file's rules aren't checked here, so one that
    // names a channel or agent that's gone can't stop a core that no longer reads them.
    let home = Home::new(&format!(
        "{MINIMAL}[[routes]]\nchannel = \"gone\"\nagent = \"nobody\"\n\
         [[routes]]\nkind = \"dm\"\nagent = 7\n[[routes]]\nwhat = 1\n"
    ));
    let config = home.load_ok();
    assert_eq!(config.legacy_routes.len(), 3);
    assert_eq!(config.legacy_routes[0]["channel"].as_str(), Some("gone"));
}

#[test]
fn agent_defaults() {
    let home = with_provider();
    home.agent("jeeves", "models = [\"anthropic/claude-sonnet-4-5\"]");
    let config = home.load_ok();
    let agent = &config.agents[&agent_id("jeeves")];
    assert_eq!(agent.id.as_str(), "jeeves");
    assert_eq!(agent.dir, home.path("agents/jeeves"));
    assert_eq!(agent.name, None);
    assert_eq!(agent.models[0].to_string(), "anthropic/claude-sonnet-4-5");
    assert_eq!(agent.compaction_model, None);
    assert!(agent.tools.is_empty());
    assert!(agent.ask.is_empty());
    assert_eq!(agent.max_iterations, None);
    assert_eq!(agent.max_iterations_jobs, DEFAULT_MAX_ITERATIONS_JOBS);
    assert_eq!(agent.max_iterations_jobs, 25);
    assert_eq!(agent.busy_mode, BusyMode::Steer);
    assert_eq!(agent.memory_cap, 2200);
    assert_eq!(agent.approval_timeout, Duration::from_secs(600));
    assert_eq!(agent.idle_reset, None);
    assert!(agent.jobs.is_empty());
    assert_eq!(agent.owner, None);
    assert!(agent.is_global());
    assert!(agent.usable_by(&UserId::new("ann").unwrap()));
    assert!(!agent.disabled);
}

#[test]
fn an_admin_disables_an_agent_with_a_key() {
    let home = with_provider();
    home.agent(
        "off",
        "disabled = true\nmodels = [\"anthropic/claude-sonnet-4-5\"]",
    );
    home.agent(
        "on",
        "disabled = false\nmodels = [\"anthropic/claude-sonnet-4-5\"]",
    );
    let config = home.load_ok();
    assert!(config.agents[&agent_id("off")].disabled);
    assert!(!config.agents[&agent_id("on")].disabled);
}

#[test]
fn a_user_agent_has_an_owner_only_that_user_may_use_and_no_jobs() {
    let home = with_provider();
    home.agent(
        "ann-helper",
        "owner = \"ann\"\nmodels = [\"anthropic/claude-sonnet-4-5\"]",
    );
    let config = home.load_ok();
    let agent = &config.agents[&agent_id("ann-helper")];
    assert_eq!(agent.owner, Some(UserId::new("ann").unwrap()));
    assert!(!agent.is_global());
    assert!(agent.usable_by(&UserId::new("ann").unwrap()));
    assert!(!agent.usable_by(&UserId::new("bob").unwrap()));

    let job = "[[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt = \"p\"";
    let home = with_provider();
    home.agent(
        "ann-helper",
        &format!("owner = \"ann\"\nmodels = [\"anthropic/m\"]\n{job}"),
    );
    assert_error(
        &home,
        "agents/ann-helper/agent.toml",
        "jobs",
        "no `[[jobs]]`",
    );

    let home = with_provider();
    home.agent("ann-helper", "owner = \"\"\nmodels = [\"anthropic/m\"]");
    assert_error(
        &home,
        "agents/ann-helper/agent.toml",
        "owner",
        "must not be empty",
    );
}

#[test]
fn validate_agent_checks_a_source_as_loading_does() {
    let home = with_provider();
    let config = home.load_ok();
    let agent = config
        .validate_agent(
            &home.root,
            "bunter",
            "name = \"Bunter\"\nmodels = [\"anthropic/claude-sonnet-4-5\"]\n",
        )
        .unwrap();
    assert_eq!(agent.id.as_str(), "bunter");
    assert_eq!(agent.dir, home.path("agents/bunter"));
    assert_eq!(agent.name.as_deref(), Some("Bunter"));
    // Nothing was written, and the loaded configuration is unchanged.
    assert!(!home.path("agents/bunter").exists());
    assert!(config.agents.is_empty());

    let error = |id: &str, source: &str| config.validate_agent(&home.root, id, source).unwrap_err();
    let bad_id = error("../x", "models = [\"anthropic/m\"]");
    assert_eq!(bad_id.file, home.path("agents"));
    assert!(bad_id.reason.contains("agent"), "{bad_id}");
    // A model's provider isn't checked: providers change while Doozers runs.
    let unchecked = config
        .validate_agent(&home.root, "bunter", "models = [\"nope/m\"]")
        .unwrap();
    assert_eq!(unchecked.models[0].provider.as_str(), "nope");
    let glob = error("bunter", "models = [\"anthropic/m\"]\ntools = [\"a b\"]");
    assert_eq!(glob.file, home.path("agents/bunter/agent.toml"));
    assert_eq!(glob.key.to_string(), "tools[0]");
    // Positioned in the source, like a file loaded at startup.
    assert!(glob.position.is_some(), "{glob}");
    // A key Doozers doesn't recognize is ignored, as at startup.
    let ignored = config
        .validate_agent(
            &home.root,
            "bunter",
            "models = [\"anthropic/m\"]\ncolour = \"x\"",
        )
        .unwrap();
    assert_eq!(ignored.id.as_str(), "bunter");
}

#[test]
fn live_config_adds_agents_without_changing_earlier_snapshots() {
    let home = with_provider();
    home.agent("jeeves", "models = [\"anthropic/claude-sonnet-4-5\"]");
    let config = home.load_ok();
    let agent = |id: &str| {
        config
            .validate_agent(&home.root, id, "models = [\"anthropic/m\"]")
            .unwrap()
    };
    let live = LiveConfig::new(std::sync::Arc::new(config.clone()));
    let before = live.get();
    let after = live.add_agent(agent("bunter")).unwrap();
    assert_eq!(after.agents.len(), 2);
    assert!(std::sync::Arc::ptr_eq(&after, &live.get()));
    assert_eq!(
        before.agents.len(),
        1,
        "an earlier snapshot keeps its agents"
    );
    // A clone shares the configuration.
    assert!(live.clone().get().agents.contains_key(&agent_id("bunter")));

    // Ids are taken ignoring case; a refusal changes nothing.
    for (id, taken) in [("bunter", "bunter"), ("JEEVES", "jeeves")] {
        assert_eq!(live.add_agent(agent(id)).unwrap_err().0.as_str(), taken);
    }
    assert!(std::sync::Arc::ptr_eq(&after, &live.get()));
}

#[test]
fn live_config_replaces_and_removes_agents_and_tells_subscribers() {
    let home = with_provider();
    home.agent("jeeves", "models = [\"anthropic/claude-sonnet-4-5\"]");
    let config = home.load_ok();
    let agent = |id: &str, source: &str| config.validate_agent(&home.root, id, source).unwrap();
    let live = LiveConfig::new(std::sync::Arc::new(config.clone()));
    let mut changes = live.subscribe();
    let jeeves = agent_id("jeeves");
    let first = live.incarnation(&jeeves).unwrap();
    let before = live.get();

    // An edit replaces the agent, keeps its incarnation, and leaves earlier snapshots alone.
    let edited = agent(
        "jeeves",
        "name = \"Jeeves\"\nmodels = [\"anthropic/claude-sonnet-4-5\"]",
    );
    let after = live.replace_agent(edited).unwrap();
    assert_eq!(after.agents[&jeeves].name.as_deref(), Some("Jeeves"));
    assert_eq!(before.agents[&jeeves].name, None);
    assert_eq!(live.incarnation(&jeeves), Some(first));
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();

    // An id nobody has can't be replaced, and nothing is announced.
    let stranger = agent("bunter", "models = [\"anthropic/m\"]");
    assert_eq!(
        live.replace_agent(stranger.clone()).unwrap_err().0,
        agent_id("bunter")
    );
    assert!(live.remove_agent(&agent_id("bunter")).is_none());
    assert!(!changes.has_changed().unwrap());

    // A removal takes the agent out of the configuration, not out of snapshots already taken.
    let removed = live.remove_agent(&jeeves).unwrap();
    assert_eq!(removed.id, jeeves);
    assert!(!live.get().agents.contains_key(&jeeves));
    assert!(after.agents.contains_key(&jeeves));
    assert_eq!(live.incarnation(&jeeves), None);
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();

    // The id is free again, and whoever takes it is another agent.
    live.add_agent(agent("jeeves", "models = [\"anthropic/m\"]"))
        .unwrap();
    let second = live.incarnation(&jeeves).unwrap();
    assert!(second > first, "{second} after {first}");
    assert!(changes.has_changed().unwrap());
}

fn instance_name(name: &str) -> InstanceName {
    InstanceName::new(name).unwrap()
}

/// A configuration with a provider `anthropic`, a channel `web`, a toolset `files` from
/// `doozers.toml`, and a stored toolset `github`.
fn with_toolsets() -> Config {
    let home = Home::new(&format!(
        "{MINIMAL}[provider.anthropic]\n[channel.web]\n\
         [toolset.files]\ncommand = \"/opt/homebrew/bin/mcp-server-filesystem\"\n"
    ));
    let mut config = home.load_running();
    test_toolsets::add_toolsets(
        &home.root,
        &mut config,
        [("github", "url = \"https://api.githubcopilot.com/mcp/\"\n")],
    );
    config
}

/// `toolset` under another name.
fn toolset_named(toolset: &ToolsetInstance, name: &str) -> ToolsetInstance {
    let mut toolset = toolset.clone();
    toolset.name = instance_name(name);
    toolset
}

#[test]
fn live_config_adds_replaces_and_removes_toolsets_and_tells_subscribers() {
    let config = with_toolsets();
    let github = config.toolsets["github"].clone();
    let live = LiveConfig::new(std::sync::Arc::new(config));
    let mut changes = live.subscribe();
    let before = live.get();

    // An addition is in the new configuration, not in snapshots taken before.
    let after = live.add_toolset(toolset_named(&github, "gh2")).unwrap();
    assert_eq!(after.toolsets.len(), 3);
    assert!(std::sync::Arc::ptr_eq(&after, &live.get()));
    assert_eq!(before.toolsets.len(), 2);
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();

    // An edit replaces the toolset of that name.
    let mut edited = toolset_named(&github, "gh2");
    edited.parallel = true;
    assert!(!after.toolsets["gh2"].parallel);
    let edited_config = live.replace_toolset(edited).unwrap();
    assert!(edited_config.toolsets["gh2"].parallel);
    assert!(!after.toolsets["gh2"].parallel);
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();

    // A name nobody has can't be replaced or removed, and nothing is announced.
    let stranger = toolset_named(&github, "nobody");
    assert_eq!(
        live.replace_toolset(stranger).unwrap_err().0.as_str(),
        "nobody"
    );
    assert!(live.remove_toolset(&instance_name("nobody")).is_none());
    assert!(!changes.has_changed().unwrap());

    // A removal takes the toolset out of the configuration, not out of earlier snapshots.
    let removed = live.remove_toolset(&instance_name("gh2")).unwrap();
    assert_eq!(removed.name.as_str(), "gh2");
    assert!(!live.get().toolsets.contains_key("gh2"));
    assert!(edited_config.toolsets.contains_key("gh2"));
    assert!(changes.has_changed().unwrap());
}

#[test]
fn live_config_keeps_a_users_toolsets_apart_from_the_global_ones_and_other_users() {
    let config = with_toolsets();
    let github = config.toolsets["github"].clone();
    let live = LiveConfig::new(std::sync::Arc::new(config));
    let (ann, bob) = (
        doozers_types::UserId::new("ann").unwrap(),
        doozers_types::UserId::new("bob").unwrap(),
    );
    let owned = |owner: &doozers_types::UserId, name: &str| {
        toolset_named(&github, name).owned_by(Some(owner.clone()))
    };

    // The name of a global toolset is free for a user, and for each user.
    live.add_toolset(owned(&ann, "github")).unwrap();
    live.add_toolset(owned(&bob, "github")).unwrap();
    let config = live.get();
    assert_eq!(
        config.toolsets.len(),
        2,
        "the global toolsets are untouched"
    );
    assert_eq!(config.user_toolsets.len(), 2);
    assert_eq!(
        config.toolset_of(Some(&ann), "github").unwrap().prefix(),
        "my_github"
    );
    assert_eq!(
        config.toolset_of(None, "github").unwrap().prefix(),
        "github"
    );
    assert!(config.toolset_of(Some(&ann), "files").is_none());

    // One user can't have the name twice, whatever its case.
    let refused = live.add_toolset(owned(&ann, "GitHub")).unwrap_err();
    assert_eq!(refused.existing.as_str(), "github");

    // An edit and a removal change one user's toolset only.
    let mut edited = owned(&ann, "github");
    edited.parallel = true;
    live.replace_toolset(edited).unwrap();
    assert!(
        live.get()
            .toolset_of(Some(&ann), "github")
            .unwrap()
            .parallel
    );
    assert!(
        !live
            .get()
            .toolset_of(Some(&bob), "github")
            .unwrap()
            .parallel
    );
    assert!(
        live.replace_toolset(owned(&bob, "files")).is_err(),
        "bob has no `files`"
    );
    let name = instance_name("github");
    assert!(live.remove_toolset(&name).is_some(), "the global one");
    assert!(live.remove_toolset_of(Some(&ann), &name).is_some());
    assert!(live.remove_toolset_of(Some(&ann), &name).is_none());
    let config = live.get();
    assert!(config.toolset_of(Some(&bob), "github").is_some());
    assert!(config.toolset_of(None, "github").is_none());
}

#[test]
fn live_config_refuses_a_toolset_name_another_toolset_has_whatever_its_case() {
    let config = with_toolsets();
    let github = config.toolsets["github"].clone();
    let live = LiveConfig::new(std::sync::Arc::new(config));
    let changes = live.subscribe();
    let before = live.get();

    for (name, existing) in [("github", "github"), ("FILES", "files")] {
        let refused = live.add_toolset(toolset_named(&github, name)).unwrap_err();
        assert_eq!(refused.existing.as_str(), existing, "{name}");
        assert!(refused.to_string().contains(existing), "{refused}");

        // A toolset may take its own name in another case, so that isn't a refusal.
        if name.eq_ignore_ascii_case("files") {
            continue;
        }
        let refused = live
            .rename_toolset(&instance_name("files"), instance_name(name))
            .unwrap_err();
        assert_eq!(
            refused,
            RenameToolsetError::Exists(InstanceExists {
                existing: instance_name(existing),
            }),
            "{name}"
        );
    }
    // Refusals change nothing and announce nothing.
    assert!(std::sync::Arc::ptr_eq(&before, &live.get()));
    assert!(!changes.has_changed().unwrap());
}

#[test]
fn live_config_takes_a_toolset_name_a_provider_or_a_channel_has() {
    let config = with_toolsets();
    let github = config.toolsets["github"].clone();
    let live = LiveConfig::new(std::sync::Arc::new(config));

    // `anthropic` is a provider and `web` a channel of the configuration.
    let added = live
        .add_toolset(toolset_named(&github, "anthropic"))
        .unwrap();
    assert!(added.toolsets.contains_key("anthropic"));
    let renamed = live
        .rename_toolset(&instance_name("files"), instance_name("WEB"))
        .unwrap();
    assert!(renamed.toolsets.contains_key("WEB"));
    assert!(renamed.providers.contains_key("anthropic"));
    assert!(renamed.channels.contains_key("web"));
}

#[test]
fn live_config_renames_a_toolset_keeping_its_settings() {
    let config = with_toolsets();
    let live = LiveConfig::new(std::sync::Arc::new(config));
    let mut changes = live.subscribe();
    let before = live.get();
    let github = instance_name("github");

    let after = live.rename_toolset(&github, instance_name("gh")).unwrap();
    assert!(!after.toolsets.contains_key("github"));
    assert_eq!(after.toolsets["gh"].name.as_str(), "gh");
    assert_eq!(
        after.toolsets["gh"].config_hash,
        before.toolsets["github"].config_hash
    );
    assert!(
        before.toolsets.contains_key("github"),
        "earlier snapshots keep the old name"
    );
    assert!(changes.has_changed().unwrap());
    changes.borrow_and_update();

    // The old name is free again, and the new one is taken.
    assert_eq!(
        live.rename_toolset(&github, instance_name("other"))
            .unwrap_err(),
        RenameToolsetError::NoSuchToolset(NoSuchToolset(github.clone()))
    );
    assert_eq!(
        live.add_toolset(toolset_named(&after.toolsets["gh"], "GH"))
            .unwrap_err()
            .existing
            .as_str(),
        "gh"
    );
    live.add_toolset(toolset_named(&after.toolsets["gh"], "github"))
        .unwrap();
    changes.borrow_and_update();

    // Changing only the case of its own name is a rename, not a conflict.
    let cased = live
        .rename_toolset(&instance_name("gh"), instance_name("GH"))
        .unwrap();
    assert!(cased.toolsets.contains_key("GH"));
    assert!(!cased.toolsets.contains_key("gh"));
    assert!(changes.has_changed().unwrap());
}

#[test]
fn agent_settings() {
    let home = with_provider();
    home.write("agents/jeeves/morning.md", "Good morning.")
        .agent(
            "jeeves",
            r#"
            name = "Jeeves"
            models = ["anthropic/claude-sonnet-4-5", "ollama/anthropic/claude"]
            compaction_model = "ollama/qwen3:8b"
            tools = ["memory_add", "github__*"]
            ask = ["github__create_*"]
            max_iterations = 50
            max_iterations_jobs = 10
            busy_mode = "queue"
            memory_cap = 4000
            approval_timeout = "5m"
            idle_reset = "12h"

            [[jobs]]
            id = "morning"
            cron = "0 8 * * 1-5"
            prompt_file = "morning.md"

            [[jobs]]
            id = "check-in"
            cron = "*/30 * * * *"
            session = "dm"
            idle_only = true
            active_hours = "08:00-22:00"
            model = "ollama/qwen3:8b"
            prompt = "Anything to tell me?"
            ask_to = "deliver_to"

            [[jobs]]
            id = "digest"
            cron = "0 18 * * *"
            prompt = "Summarize the day."
            dm_excerpt = 20
            "#,
        );
    let config = home.load_ok();
    let agent = &config.agents[&agent_id("jeeves")];
    assert_eq!(agent.name.as_deref(), Some("Jeeves"));
    assert_eq!(agent.models[1].provider.as_str(), "ollama");
    assert_eq!(agent.models[1].model, "anthropic/claude");
    assert_eq!(agent.compaction_model.as_ref().unwrap().model, "qwen3:8b");
    assert_eq!(agent.tools, ["memory_add", "github__*"]);
    assert_eq!(agent.ask, ["github__create_*"]);
    assert_eq!(agent.max_iterations, Some(50));
    assert_eq!(agent.max_iterations_jobs, 10);
    assert_eq!(agent.busy_mode, BusyMode::Queue);
    assert_eq!(agent.memory_cap, 4000);
    assert_eq!(agent.approval_timeout, Duration::from_secs(300));
    assert_eq!(agent.idle_reset, Some(Duration::from_secs(12 * 3600)));

    let [morning, check_in, digest] = &agent.jobs[..] else {
        panic!("{:?}", agent.jobs)
    };
    assert_eq!(morning.id, "morning");
    assert_eq!(morning.session, JobSession::Isolated);
    assert!(!morning.idle_only);
    assert_eq!(morning.active_hours, None);
    assert_eq!(morning.model, None);
    assert_eq!(
        morning.prompt,
        JobPrompt::File(home.path("agents/jeeves/morning.md"))
    );
    assert_eq!(morning.ask_to, None);
    assert_eq!(morning.dm_excerpt, None);

    assert_eq!(check_in.session, JobSession::Dm);
    assert!(check_in.idle_only);
    assert_eq!(
        check_in.active_hours,
        Some(ActiveHours::parse("08:00-22:00").unwrap())
    );
    assert_eq!(
        check_in.model.as_ref().unwrap().to_string(),
        "ollama/qwen3:8b"
    );
    assert_eq!(
        check_in.prompt,
        JobPrompt::Inline("Anything to tell me?".into())
    );
    assert_eq!(check_in.ask_to, Some(AskTo::DeliverTo));

    assert_eq!(digest.dm_excerpt, Some(20));
}

#[test]
fn an_agent_time_zone_is_an_unknown_key_now_that_users_set_their_own() {
    let home = with_provider();
    home.agent(
        "jeeves",
        "models = [\"anthropic/claude-sonnet-4-5\"]\ntimezone = \"Europe/London\"\n",
    );
    assert_eq!(unknown_keys(&home.load_ok()), ["timezone"]);
}

#[test]
fn an_agent_whose_models_name_no_provider_loads() {
    let home = with_provider();
    home.agent(
        "jeeves",
        "models = [\"gone/m\", \"anthropic/m\"]\ncompaction_model = \"other/m\"\n\
         [[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt = \"p\"\nmodel = \"nope/m\"\n",
    );
    let config = home.load_ok();
    let agent = &config.agents[&AgentId::new("jeeves").unwrap()];
    assert_eq!(agent.models[0].to_string(), "gone/m");
    assert_eq!(
        agent.compaction_model.as_ref().unwrap().to_string(),
        "other/m"
    );
    assert_eq!(agent.jobs[0].model.as_ref().unwrap().to_string(), "nope/m");
}

#[test]
fn agent_rules() {
    let model = "models = [\"anthropic/m\"]";
    let job = "[[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt = \"p\"";
    let cases: Vec<(String, &str, &str)> = vec![
        ("name = \"x\"".into(), "", "missing field `models`"),
        ("models = []".into(), "models", "at least one model"),
        (
            "models = [\"claude\"]".into(),
            "models[0]",
            "<provider instance>/<model id>",
        ),
        (
            format!("{model}\nmax_iterations = 0"),
            "max_iterations",
            "at least 1",
        ),
        (
            format!("{model}\nmax_iterations_jobs = 0"),
            "max_iterations_jobs",
            "at least 1",
        ),
        (
            format!("{model}\nmax_iterations = -1"),
            "max_iterations",
            "invalid value",
        ),
        (
            format!("{model}\nmemory_cap = 0"),
            "memory_cap",
            "at least 1",
        ),
        (
            format!("{model}\nbusy_mode = \"wait\""),
            "busy_mode",
            "unknown variant `wait`",
        ),
        (
            format!("{model}\napproval_timeout = \"10\""),
            "approval_timeout",
            "invalid duration",
        ),
        (
            format!("{model}\napproval_timeout = \"0s\""),
            "approval_timeout",
            "longer than 0s",
        ),
        (
            format!("{model}\nidle_reset = \"0m\""),
            "idle_reset",
            "longer than 0s",
        ),
        (
            format!("{model}\ntools = [\"memory\", \"\"]"),
            "tools[1]",
            "invalid tool glob",
        ),
        (
            format!("{model}\nask = [\"a b\"]"),
            "ask[0]",
            "invalid tool glob",
        ),
        (
            format!("{model}\n[[jobs]]\ncron = \"0 8 * * *\"\nprompt = \"p\""),
            "jobs[0]",
            "missing field `id`",
        ),
        (
            format!("{model}\n{job}\n{job}"),
            "jobs[1].id",
            "already has id \"j\"",
        ),
        (
            format!("{model}\n[[jobs]]\nid = \"a_b\"\ncron = \"0 8 * * *\"\nprompt = \"p\""),
            "jobs[0].id",
            "invalid job name",
        ),
        (
            format!("{model}\n[[jobs]]\nid = \"j\"\ncron = \"0 8 * *\"\nprompt = \"p\""),
            "jobs[0].cron",
            "invalid cron pattern",
        ),
        (
            format!("{model}\n[[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\""),
            "jobs[0]",
            "missing `prompt` or `prompt_file`",
        ),
        (
            format!("{model}\n{job}\nprompt_file = \"p.md\""),
            "jobs[0].prompt_file",
            "not both",
        ),
        (
            format!("{model}\n[[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt = \" \""),
            "jobs[0].prompt",
            "not be empty",
        ),
        (
            format!(
                "{model}\n[[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt_file = \"none.md\""
            ),
            "jobs[0].prompt_file",
            "does not exist",
        ),
        (
            format!(
                "{model}\n[[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt_file = \"../x.md\""
            ),
            "jobs[0].prompt_file",
            "no `..`",
        ),
        (
            format!("{model}\n{job}\nactive_hours = \"8-22\""),
            "jobs[0].active_hours",
            "HH:MM-HH:MM",
        ),
        (
            format!("{model}\n{job}\nsession = \"dm\"\ndm_excerpt = 5"),
            "jobs[0].dm_excerpt",
            "only for",
        ),
        (
            format!("{model}\n{job}\nsession = \"group\""),
            "jobs[0].session",
            "unknown variant `group`",
        ),
        (
            format!("{model}\n{job}\nask_to = \"owner\""),
            "jobs[0].ask_to",
            "unknown variant `owner`",
        ),
    ];
    for (toml, key, reason) in cases {
        let home = with_provider();
        home.agent("jeeves", &toml);
        assert_error(&home, "agents/jeeves/agent.toml", key, reason);
    }
}

#[test]
fn unknown_agent_keys_are_ignored_and_reported_after_those_of_doozers_toml() {
    let home = with_provider();
    home.agent(
        "jeeves",
        "models = [\"anthropic/m\"]\ncolour = \"stephen\"\n\
         [[jobs]]\nid = \"j\"\ncron = \"0 8 * * *\"\nprompt = \"p\"\ndeliver_to = \"stephen\"\n",
    )
    .agent("bunter", "models = [\"anthropic/m\"]\ntoools = [\"x\"]\n");
    let source = std::fs::read_to_string(home.path("doozers.toml")).unwrap();
    std::fs::write(home.path("doozers.toml"), format!("typo = 1\n{source}")).unwrap();
    let config = home.load_ok();
    assert_eq!(config.agents.len(), 2);
    assert_eq!(
        config.agents[&AgentId::new("jeeves").unwrap()].jobs.len(),
        1
    );
    let shown: Vec<String> = config
        .unknown_keys
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        shown,
        [
            format!(
                "{}:1:1: unknown key `typo` (ignored)",
                home.path("doozers.toml").display()
            ),
            format!(
                "{}:2:1: unknown key `toools` (ignored)",
                home.path("agents/bunter/agent.toml").display()
            ),
            format!(
                "{}:2:1: unknown key `colour` (ignored)",
                home.path("agents/jeeves/agent.toml").display()
            ),
            format!(
                "{}:7:1: unknown key `jobs[0].deliver_to` (ignored)",
                home.path("agents/jeeves/agent.toml").display()
            ),
        ]
    );
}

#[test]
fn agent_directories() {
    let home = with_provider();
    home.agent("jeeves", "models = [\"anthropic/m\"]")
        .write("agents/README.md", "ignored")
        .write(".hidden/agent.toml", "ignored")
        .write("agents/.trash/agent.toml", "not even TOML");
    let config = home.load_ok();
    assert_eq!(
        config
            .agents
            .keys()
            .map(AgentId::as_str)
            .collect::<Vec<_>>(),
        ["jeeves"]
    );

    let home = with_provider();
    home.agent("my_agent", "models = [\"anthropic/m\"]");
    assert_error(&home, "agents/my_agent", "", "invalid agent name");

    let home = with_provider();
    std::fs::create_dir_all(home.path("agents/empty")).unwrap();
    assert_error(&home, "agents/empty", "", "needs an agent.toml");
}

/// The `toml` code blocks of a Markdown document whose first line is `# ~/.doozers/<path>`
/// (optionally followed by a note), as (path, contents).
fn documented_files(markdown: &str) -> Vec<(&str, String)> {
    let mut files = Vec::new();
    let mut lines = markdown.lines();
    while let Some(line) = lines.next() {
        if line != "```toml" {
            continue;
        }
        let block: Vec<&str> = lines.by_ref().take_while(|l| *l != "```").collect();
        let path = block
            .first()
            .and_then(|l| l.strip_prefix("# ~/.doozers/"))
            .and_then(|l| l.split_whitespace().next());
        if let Some(path) = path {
            files.push((path, block.join("\n")));
        }
    }
    files
}

#[test]
fn the_documented_full_example_is_valid() {
    let doc = include_str!("../../../../Docs/user/configuration.md");
    let files = documented_files(doc);
    let paths: Vec<&str> = files.iter().map(|(path, _)| *path).collect();
    assert_eq!(paths, ["doozers.toml", "agents/jeeves/agent.toml"]);
    let home = Home::new("");
    for (path, contents) in &files {
        home.write(path, contents);
    }
    home.write("agents/jeeves/morning.md", "Plan my day.");
    let config = home.load_ok();
    assert_eq!(config.agents.len(), 1);
    assert_eq!(config.agents[&agent_id("jeeves")].jobs.len(), 2);
    assert!(config.channels.contains_key("libera"));
}

/// Instances whose credentials come from `secrets.toml`, the environment, and literals.
const WITH_SECRETS: &str = r#"
[provider.anthropic]
config = { api_key = { secret = "anthropic" }, region = "us" }

[channel.mail]
component = "email"
address = "https://mail.example.com:7443"
auth = { oauth = { token_url = "https://auth.example.com/token", client_id = "doozers", client_secret = { secret = "mail" }, scopes = ["chat", "admin"] } }

[channel.relay]
component = "irc"
address = "https://relay.example.com"
auth = { bearer = "literal-bearer" }

[toolset.files]
command = "/bin/files"
env = { FILES_TOKEN = { secret = "files" }, MODE = "ro" }
"#;

const SECRETS: &str =
    "anthropic = \"sk-ant-1\"\nmail = \"mail-secret\"\nfiles = \"files-secret\"\n";

#[test]
fn secret_references_resolve() {
    let home = Home::new(&format!("{MINIMAL}{WITH_SECRETS}"));
    home.secrets(SECRETS, 0o600);
    let config = home.load_running();

    let anthropic = &config.providers["anthropic"].config;
    assert_eq!(anthropic.to_json()["api_key"], "sk-ant-1");
    assert_eq!(anthropic.redacted()["api_key"], "<redacted>");
    assert_eq!(anthropic.redacted()["region"], "us");

    // A remote plugin's `auth` is kept for the one-time import, resolved: the table is read, but
    // the credentials aren't a part of the plugin's address.
    let legacy = |name: &str| {
        let key = (Kind::Channel, InstanceName::new(name).unwrap());
        config.legacy_plugin_auth[&key].auth.clone().unwrap()
    };
    let Auth::OAuth(oauth) = legacy("mail") else {
        panic!()
    };
    assert_eq!(oauth.token_url.as_str(), "https://auth.example.com/token");
    assert_eq!(oauth.client_id, "doozers");
    assert_eq!(oauth.client_secret.expose(), "mail-secret");
    assert_eq!(oauth.scopes, ["chat", "admin"]);
    assert_eq!(legacy("relay"), Auth::Bearer(Secret::new("literal-bearer")));
    // An `env` entry that no field declares and that is a reference isn't passed on: nothing
    // reads it. The text entry stays.
    let ToolsetTransport::Stdio(files) = &config.toolsets["files"].transport else {
        panic!()
    };
    assert!(!files.env.contains_key("FILES_TOKEN"));
    assert_eq!(files.env["MODE"].expose(), "ro");
    let references: Vec<_> = config
        .legacy_references
        .iter()
        .map(|r| (r.key.to_string(), r.purpose))
        .collect();
    assert!(references.contains(&("toolset.files.env.FILES_TOKEN".to_owned(), Purpose::Ignored)));
    assert!(references.contains(&(
        "provider.anthropic.config.api_key".to_owned(),
        Purpose::Import
    )));

    // Nothing that holds a credential shows it in `Debug`.
    let debug = format!("{config:?}");
    for value in ["sk-ant-1", "mail-secret", "files-secret", "literal-bearer"] {
        assert!(!debug.contains(value), "{value} in {debug}");
    }
    assert!(debug.contains("<redacted>"));
}

#[test]
fn a_leftover_secrets_toml_is_ignored_whatever_its_mode_and_contents() {
    for (contents, mode) in [
        (SECRETS, 0o644),
        (SECRETS, 0o660),
        ("", 0o644),
        ("token = 98765432\n", 0o600),
        ("not toml at all {{{", 0o600),
    ] {
        let home = Home::new(MINIMAL);
        home.secrets(contents, mode);
        let config = home.load_ok();
        assert_eq!(config.legacy_secrets_file, Some(home.path("secrets.toml")));
    }
    let home = Home::new(MINIMAL);
    assert_eq!(home.load_ok().legacy_secrets_file, None);
}

#[test]
fn a_reference_that_cannot_be_resolved_is_not_a_load_error() {
    let cases = [
        (
            "[provider.anthropic]\nconfig = { api_key = { secret = \"nope\" } }",
            "provider.anthropic.config.api_key",
            "no secret \"nope\" in",
        ),
        (
            "[provider.anthropic]\nconfig = { api_key = { env = 1 } }",
            "provider.anthropic.config.api_key",
            "non-empty string",
        ),
    ];
    for (toml, key, reason) in cases {
        let home = Home::new(&format!("{MINIMAL}{toml}\n"));
        home.secrets("other = \"x\"\n", 0o644);
        let config = home.load_ok();
        let unresolved = config
            .providers
            .values()
            .map(|p| &p.config)
            .flat_map(|c| c.unresolved())
            .find(|u| u.key.to_string() == key)
            .unwrap_or_else(|| panic!("{key} isn't listed"));
        assert!(unresolved.reason.contains(reason), "{unresolved}");
    }
    // No secrets.toml at all is a reason too.
    let home = Home::new(&format!(
        "{MINIMAL}[provider.anthropic]\nconfig = {{ api_key = {{ secret = \"anthropic\" }} }}\n"
    ));
    let config = home.load_ok();
    let reason = &config.providers["anthropic"].config.unresolved()[0].reason;
    assert!(reason.contains("does not exist"), "{reason}");
}

const ENVIRONMENT_WITH_REFERENCES: &str = "[environment.docker]\ncomponent = \"docker\"\n\
    config = { user = \"me\", password = { secret = \"registry\" }, token = { env = \"GITHUB_TOKEN\" } }\n";

/// An environment's `config` has no place in the secret store yet, so its references are read at
/// every start, from `secrets.toml` and the environment, and a warning says they stay.
#[test]
fn an_environments_references_are_resolved_at_every_start() {
    let home = Home::new(&format!("{MINIMAL}{ENVIRONMENT_WITH_REFERENCES}"));
    home.secrets("registry = \"reg-pw\"\n", 0o600);
    let config = home.load_ok();
    let docker = &config.environments["docker"].config;
    assert_eq!(docker.to_json()["password"], "reg-pw");
    assert_eq!(docker.to_json()["token"], "env-github-token");
    assert_eq!(docker.to_json()["user"], "me");
    assert_eq!(docker.redacted()["password"], "<redacted>");
    assert!(docker.unresolved().is_empty());
    assert!(
        config
            .legacy_references
            .iter()
            .all(|reference| reference.purpose == Purpose::Environment)
    );

    // The references stay, and so does the file, whatever channels await an import.
    let warnings = config.legacy_warnings(&[]);
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    for warning in &warnings {
        assert!(warning.contains("Keep it"), "{warning}");
        assert!(warning.contains("#238"), "{warning}");
        assert!(!warning.contains("delete it"), "{warning}");
        assert!(!warning.contains("reg-pw"), "{warning}");
    }
    assert!(warnings[2].contains("secrets.toml"), "{warnings:?}");
}

#[test]
fn an_environments_reference_that_cannot_be_resolved_is_a_load_error() {
    // Starting without the registry password would only fail later, when an image is pulled.
    let home = Home::new(&format!("{MINIMAL}{ENVIRONMENT_WITH_REFERENCES}"));
    home.secrets("other = \"x\"\n", 0o600);
    assert_error(
        &home,
        "doozers.toml",
        "environment.docker.config.password",
        "no secret \"registry\" in",
    );
    let home = Home::new(&format!(
        "{MINIMAL}[environment.docker]\ncomponent = \"docker\"\n\
         config = {{ password = {{ env = \"UNSET_REGISTRY_PASSWORD\" }} }}\n"
    ));
    assert_error(
        &home,
        "doozers.toml",
        "environment.docker.config.password",
        "UNSET_REGISTRY_PASSWORD is not set",
    );
}

#[test]
fn auth_and_env_rules() {
    let remote = "[channel.x]\ncomponent = \"irc\"\naddress = \"https://x\"";
    let cases = [
        (
            "[channel.web]\nauth = { bearer = \"t\" }",
            "channel.web.auth",
            "built-in",
        ),
        (
            "[channel.x]\nauth = { bearer = \"t\" }",
            "channel.x.auth",
            "without `address`",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nauth = { bearer = \"t\" }",
            "toolset.t.auth",
            "without `url`",
        ),
        (
            &format!("{remote}\nauth = {{}}"),
            "channel.x.auth",
            "or { oauth",
        ),
        (
            &format!("{remote}\nauth = {{ bearer = \"a\", oauth = {{}} }}"),
            "channel.x.auth",
            "must be",
        ),
        (
            &format!("{remote}\nauth = {{ basic = \"a\" }}"),
            "channel.x.auth.basic",
            "unknown auth",
        ),
        (
            &format!("{remote}\nauth = {{ basic = {{ username = \"u\", password = \"p\" }} }}"),
            "channel.x.auth.basic",
            "unknown auth",
        ),
        (
            "[environment.far]\ncomponent = \"docker\"\naddress = \"http://127.0.0.1:9000\"\n\
             auth = { basic = { username = \"u\", password = \"p\" } }",
            "environment.far.auth.basic",
            "unknown auth",
        ),
        (
            &format!("{remote}\nauth = {{ bearer = [] }}"),
            "channel.x.auth.bearer",
            "not array",
        ),
        (
            &format!(
                "{remote}\nauth = {{ oauth = {{ token_url = \"https://t\", client_id = \"c\" }} }}"
            ),
            "channel.x.auth.oauth",
            "missing field `client_secret`",
        ),
        (
            &format!(
                "{remote}\nauth = {{ oauth = {{ token_url = \"http://t.example.com\", \
                 client_id = \"c\", client_secret = \"s\" }} }}"
            ),
            "channel.x.auth.oauth.token_url",
            "insecure = true",
        ),
        (
            &format!(
                "{remote}\nauth = {{ oauth = {{ token_url = \"https://t\", client_id = 5, \
                 client_secret = \"s\" }} }}"
            ),
            "channel.x.auth.oauth.client_id",
            "must be a string",
        ),
        (
            &format!(
                "{remote}\nauth = {{ oauth = {{ token_url = \"https://t\", client_id = \"c\", \
                 client_secret = \"s\", scopes = [1] }} }}"
            ),
            "channel.x.auth.oauth.scopes[0]",
            "must be a string",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nenv = \"A=b\"",
            "toolset.t.env",
            "must be a table",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nenv = { \"A=B\" = \"c\" }",
            "toolset.t.env.\"A=B\"",
            "variable name",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nenv = { A = 1 }",
            "toolset.t.env.A",
            "not integer",
        ),
        (
            "[provider.anthropic]\nconfig = \"sk-123\"",
            "provider.anthropic.config",
            "must be a table",
        ),
    ];
    for (toml, key, reason) in cases {
        let home = Home::new(&format!("{MINIMAL}{toml}\n"));
        let remote_plugin = [
            ("channel.x.auth", Kind::Channel, "x"),
            ("environment.far.auth", Kind::Environment, "far"),
        ]
        .into_iter()
        .find(|(prefix, _, _)| key.starts_with(prefix));
        if let Some((table_key, kind, name)) =
            remote_plugin.filter(|_| !reason.contains("without `address`"))
        {
            // The `auth` of a remote plugin is only read for the one-time import, so a problem in
            // it isn't a load error: it is kept, and fails the import.
            let config = home.load_ok();
            let legacy = &config.legacy_plugin_auth[&(kind, InstanceName::new(name).unwrap())];
            assert_eq!(legacy.key.to_string(), table_key);
            let error = legacy.auth.as_ref().unwrap_err();
            assert!(
                error.contains(&format!(": {key}: ")),
                "{error}\nexpected key: {key}"
            );
            assert!(error.contains(reason), "{error}\nexpected reason: {reason}");
        } else {
            assert_error(&home, "doozers.toml", key, reason);
        }
    }
}

#[test]
fn errors_never_show_credential_values() {
    // Values at credential paths, even literal ones of the wrong type, stay out of errors.
    let cases = [
        "[channel.x]\ncomponent = \"irc\"\naddress = \"https://x\"\nauth = { bearer = 98765432 }",
        "[channel.x]\ncomponent = \"irc\"\naddress = \"https://x\"\nauth = \"98765432\"",
        "[toolset.t]\ncommand = \"/x\"\nenv = { TOKEN = 98765432 }",
        "[toolset.t]\ncommand = \"/x\"\nenv = \"98765432\"",
        "[provider.anthropic]\nconfig = \"98765432\"",
        "[provider.anthropic]\nconfig = 98765432",
    ];
    for toml in cases {
        let home = Home::new(&format!("{MINIMAL}{toml}\n"));
        // A remote plugin's `auth` isn't a load error: it fails the import, with the same care.
        let shown = match home.load() {
            Err(err) => format!("{err} {err:?}"),
            Ok(config) => format!("{:?}", config.legacy_plugin_auth),
        };
        assert!(!shown.contains("98765432"), "{shown}");
    }
    let home = Home::new(&format!(
        "{MINIMAL}[provider.anthropic]\nconfig = {{ api_key = {{ secret = \"token\" }} }}\n"
    ));
    home.secrets("token = 98765432\n", 0o600);
    let config = home.load_ok();
    let shown = format!(
        "{config:?} {:?}",
        config.providers["anthropic"].config.unresolved()
    );
    assert!(!shown.contains("98765432"), "{shown}");
}

#[test]
fn sandbox_grants() {
    let home = Home::new(MINIMAL);
    let own = home.path("data/toolset/files");
    home.write(
        "doozers.toml",
        &format!(
            "{MINIMAL}[channel.irc]\n\
             [channel.libera]\ncomponent = \"irc\"\n\
             sandbox = {{ network = [\"tcp:6697\"], read = [\"/opt/homebrew/\"], min_abi = 4 }}\n\
             [toolset.files]\ncommand = \"/bin/files\"\n\
             sandbox = {{ read = [\"/Users/me/Documents\"], write = [{own:?}, \"{own}/./tmp\"], \
             unix = [\"/var/run/docker.sock\"] }}\n\
             [toolset.fetch]\ncommand = \"/bin/fetch\"\nsandbox = {{ network = true }}\n\
             [toolset.shell]\ncommand = \"/bin/sh\"\nunsandboxed = true\n",
            own = own.display()
        ),
    );
    let config = home.load_running();
    let launch = |name: &str| match &config.channels[name].runtime {
        ChannelRuntime::Plugin(launch) => launch.sandbox.clone(),
        other => panic!("{other:?}"),
    };
    let stdio = |name: &str| match &config.toolsets[name].transport {
        ToolsetTransport::Stdio(stdio) => stdio.sandbox.clone(),
        other => panic!("{other:?}"),
    };

    // Channels get the network by default, stdio toolsets don't.
    assert_eq!(
        launch("irc").grants,
        Grants {
            network: NetworkGrant::All,
            ..Grants::default()
        }
    );
    let libera = launch("libera").grants;
    assert_eq!(libera.network, NetworkGrant::TcpPorts(vec![6697]));
    assert_eq!(libera.read, [PathBuf::from("/opt/homebrew")]);
    assert_eq!(libera.min_abi, Some(4));

    let files = stdio("files");
    assert!(!files.unsandboxed);
    assert_eq!(files.grants.network, NetworkGrant::None);
    assert_eq!(files.grants.read, [PathBuf::from("/Users/me/Documents")]);
    assert_eq!(files.grants.write, [own.clone(), own.join("tmp")]);
    assert_eq!(files.grants.unix, [PathBuf::from("/var/run/docker.sock")]);
    assert_eq!(files.grants.min_abi, None);
    assert_eq!(stdio("fetch").grants.network, NetworkGrant::All);
    let shell = stdio("shell");
    assert!(shell.unsandboxed);
    assert_eq!(shell.grants.network, NetworkGrant::None);
}

#[test]
fn sandbox_rules() {
    let shapes = [
        ("[channel.web]", "channel.web", "built-in"),
        (
            "[channel.x]\ncomponent = \"irc\"\naddress = \"https://x\"",
            "channel.x",
            "remote channel",
        ),
        (
            "[toolset.t]\ncommand = \"/x\"\nunsandboxed = true",
            "toolset.t",
            "no effect",
        ),
    ];
    for (toml, key, reason) in shapes {
        let home = Home::new(&format!("{MINIMAL}{toml}\nsandbox = {{}}\n"));
        assert_error(&home, "doozers.toml", &format!("{key}.sandbox"), reason);
    }

    let grants = [
        ("read = [\"relative\"]", "read[0]", "not an absolute path"),
        ("write = [\"/a/../b\"]", "write[0]", "`..`"),
        ("network = \"on\"", "network", "true, false, or a list"),
        ("network = [\"udp:53\"]", "network", "tcp:<port>"),
        ("min_abi = 0", "min_abi", "at least 1"),
    ];
    for (toml, key, reason) in grants {
        let home = Home::new(&format!(
            "{MINIMAL}[toolset.t]\ncommand = \"/x\"\nsandbox = {{ {toml} }}\n"
        ));
        assert_error(
            &home,
            "doozers.toml",
            &format!("toolset.t.sandbox.{key}"),
            reason,
        );
    }
}

#[test]
fn grants_must_not_overlap_the_data_root() {
    let home = Home::new(MINIMAL);
    let root = home.root.root().to_path_buf();
    let parent = root.parent().unwrap().to_path_buf();
    let overlapping = [
        root.clone(),
        root.join("doozers.toml"),
        root.join("secrets.toml"),
        root.join("plugins"),
        root.join("agents/jeeves"),
        root.join("data"),
        root.join("data/toolset"),
        root.join("data/toolset/other"),
        root.join("data/toolset/t-other"),
        // Another kind's directory of the same name isn't the toolset's own.
        root.join("data/channel"),
        root.join("data/channel/t"),
        root.join("data/provider/t"),
        root.join("run/admin.sock"),
        parent.clone(),
        PathBuf::from("/"),
    ];
    let grant = |key: &str, paths: &[&Path]| {
        let paths: Vec<String> = paths.iter().map(|p| format!("{p:?}")).collect();
        home.write(
            "doozers.toml",
            &format!(
                "{MINIMAL}[toolset.t]\ncommand = \"/x\"\nsandbox = {{ {key} = [{}] }}\n",
                paths.join(", ")
            ),
        );
    };
    for key in ["read", "write", "unix"] {
        for path in &overlapping {
            grant(key, &[path]);
            assert_error(
                &home,
                "doozers.toml",
                &format!("toolset.t.sandbox.{key}[0]"),
                "overlaps the data root",
            );
        }
    }
    // The instance's own data directory, and anything in it, may be granted.
    let own = root.join("data/toolset/t");
    grant("write", &[&own, &own.join("cache")]);
    home.load_ok();
    // A sibling of the root that shares a name prefix is not inside it.
    grant("read", &[Path::new(&format!("{}-backup", root.display()))]);
    home.load_ok();
}

#[test]
fn grants_through_a_symlink_into_the_data_root_are_rejected() {
    let home = Home::new(MINIMAL);
    let link = home.dir.path().with_extension("link");
    std::os::unix::fs::symlink(home.root.root(), &link).unwrap();
    let grant = link.join("secrets.toml");
    home.write(
        "doozers.toml",
        &format!("{MINIMAL}[toolset.t]\ncommand = \"/x\"\nsandbox = {{ read = [{grant:?}] }}\n"),
    );
    let result = home.load();
    std::fs::remove_file(&link).unwrap();
    let err = result.unwrap_err();
    assert_eq!(err.key.to_string(), "toolset.t.sandbox.read[0]");
    assert!(err.reason.contains("overlaps the data root"), "{err}");
}

#[test]
fn check_grant_applies_the_same_rule() {
    let home = Home::new(MINIMAL);
    let name = InstanceName::new("files").unwrap();
    let key = home.root.secret_key_file();
    assert!(
        check_grant(
            &home.root,
            &key,
            Kind::Toolset,
            &name,
            Path::new("/opt/homebrew")
        )
        .is_ok()
    );
    assert!(
        check_grant(
            &home.root,
            &key,
            Kind::Toolset,
            &name,
            &home.path("data/toolset/files/x")
        )
        .is_ok()
    );
    let err = check_grant(
        &home.root,
        &key,
        Kind::Toolset,
        &name,
        &home.path("plugins"),
    )
    .unwrap_err();
    assert!(err.contains("overlaps the data root"), "{err}");
}

#[test]
fn grants_must_not_write_where_binaries_live() {
    use std::os::unix::fs::PermissionsExt;

    let tools = tempfile::tempdir().unwrap();
    let tools = tools.path();
    let executable = |relative: &str| {
        let path = tools.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let doozers = executable("doozers-bin/doozers");
    executable("path/doozers-channel-irc");
    executable("path/uvx");
    let server = executable("venv/bin/server");
    let real_shell = executable("real/shell");
    std::fs::create_dir_all(tools.join("other")).unwrap();
    std::os::unix::fs::symlink(&real_shell, tools.join("path/shell")).unwrap();
    let path_var = tools.join("path").into_os_string();
    let env = move |name: &str| (name == "PATH").then(|| path_var.clone());

    let home = Home::new(MINIMAL);
    let load = |instance: &str, sandbox: &str, doozers_exe: Option<PathBuf>| {
        let mut toml = format!(
            "{MINIMAL}[channel.irc]\n[toolset.venv]\ncommand = {server:?}\n\
             [toolset.uv]\ncommand = \"uvx\"\n[toolset.shell]\ncommand = \"shell\"\n"
        );
        toml = toml.replace(
            &format!("[{instance}]\n"),
            &format!("[{instance}]\nsandbox = {{ {sandbox} }}\n"),
        );
        home.write("doozers.toml", &toml);
        let options = LoadOptions {
            env: &env,
            doozers_exe,
            ..LoadOptions::default()
        };
        Config::load_with(&home.root, &options)
    };
    let dir = |relative: &str| format!("{:?}", tools.join(relative));

    let rejected = [
        ("channel.irc", "write", "doozers-bin", "the doozers binary"),
        (
            "channel.irc",
            "write",
            "doozers-bin/doozers",
            "the doozers binary",
        ),
        ("channel.irc", "write", "path", "channel irc's plugin"),
        (
            "toolset.venv",
            "unix",
            "path/plugin.sock",
            "channel irc's plugin",
        ),
        ("toolset.shell", "write", "venv", "toolset venv's server"),
        (
            "toolset.venv",
            "write",
            "venv/bin/cache",
            "toolset venv's server",
        ),
        ("toolset.venv", "write", "real", "toolset shell's server"),
    ];
    for (instance, key, grant, what) in rejected {
        let err = load(
            instance,
            &format!("{key} = [{}]", dir(grant)),
            Some(doozers.clone()),
        )
        .unwrap_err();
        assert_eq!(
            err.key.to_string(),
            format!("{instance}.sandbox.{key}[0]"),
            "{err}"
        );
        assert!(err.reason.contains(what), "{grant}: {err}");
        assert!(err.reason.contains("may read there"), "{err}");
        assert!(err.position.is_some(), "{err}");
    }
    // A directory holding only `uvx`, found on PATH, is protected too.
    std::fs::remove_file(tools.join("path/doozers-channel-irc")).unwrap();
    std::fs::remove_file(tools.join("path/shell")).unwrap();
    let err = load("toolset.venv", &format!("write = [{}]", dir("path")), None).unwrap_err();
    assert!(err.reason.contains("toolset uv's server"), "{err}");

    // Reading is fine, and so is writing elsewhere.
    for (instance, sandbox) in [
        (
            "channel.irc",
            format!("read = [{}, {}]", dir("path"), dir("doozers-bin")),
        ),
        ("toolset.venv", format!("write = [{}]", dir("other"))),
    ] {
        load(instance, &sandbox, Some(doozers.clone())).unwrap_or_else(|e| panic!("{e}"));
    }
    // Without a known doozers binary, its directory isn't checked.
    load(
        "channel.irc",
        &format!("write = [{}]", dir("doozers-bin")),
        None,
    )
    .unwrap_or_else(|e| panic!("{e}"));
}

#[test]
fn toolset_skill_directories_must_not_be_writable_by_plugins() {
    let outside = tempfile::tempdir().unwrap();
    let skills = outside.path().join("skills");
    let home = Home::new(MINIMAL);
    let write = |toml: &str| {
        home.write("doozers.toml", &format!("{MINIMAL}{toml}"));
    };

    // A write grant on the skills, or on a directory holding them.
    for grant in [
        skills.clone(),
        outside.path().to_owned(),
        skills.join("demo"),
    ] {
        write(&format!(
            "[toolset.docs]\ncommand = \"/x\"\nskills = [{skills:?}]\n\
             [channel.irc]\nsandbox = {{ write = [{grant:?}] }}\n"
        ));
        assert_error(
            &home,
            "doozers.toml",
            "channel.irc.sandbox.write[0]",
            "toolset docs's skills",
        );
    }

    // Skills inside the plugins' data directories.
    let data = home
        .root
        .plugin_data_dir(Kind::Channel, "irc")
        .unwrap()
        .join("skills");
    write(&format!(
        "[toolset.docs]\ncommand = \"/x\"\nskills = [{data:?}]\n"
    ));
    assert_error(
        &home,
        "doozers.toml",
        "toolset.docs.skills[0]",
        "overlaps the plugins' data directories",
    );

    // Read grants are fine.
    write(&format!(
        "[toolset.docs]\ncommand = \"/x\"\nskills = [{skills:?}]\n\
         [channel.irc]\nsandbox = {{ read = [{skills:?}] }}\n"
    ));
    home.load_ok();
}

#[test]
fn config_hashes_follow_the_instance_table_as_written() {
    let hashes = |doozers_toml: &str, secrets: &str| {
        let home = Home::new(&format!("{MINIMAL}{doozers_toml}"));
        home.secrets(secrets, 0o600);
        let config = home.load_running();
        (
            config.providers["anthropic"].config_hash,
            config.channels["libera"].config_hash,
            config.toolsets["files"].config_hash,
        )
    };
    let base = hashes(
        r##"
[provider.anthropic]
config = { api_key = { secret = "anthropic" } }

[channel.libera]
component = "irc"
sandbox = { network = ["tcp:6697"] }
config = { server = "irc.libera.chat:6697", channels = ["#giles"] }

[toolset.files]
command = "/bin/files"
args = ["/docs"]
env = { TOKEN = { secret = "files" } }
"##,
        "anthropic = \"one\"\nfiles = \"two\"\n",
    );

    // Reordered, reformatted, other instances added, and different secret values: same hashes.
    let same = hashes(
        r##"
[toolset.files]   # comment
env.TOKEN.secret = "files"
args = [ "/docs", ]
command = '/bin/files'

[toolset.other]
command = "/bin/other"

[channel.libera.config]
channels = ["#giles"]
server = "irc.libera.chat:6697"

[channel.libera]
component = "irc"
sandbox.network = ["tcp:6697"]

[provider.anthropic.config.api_key]
secret = "anthropic"
"##,
        "anthropic = \"changed\"\nfiles = \"changed too\"\n",
    );
    assert_eq!(same, base);

    // A changed value changes that instance's hash and no other.
    let changed = hashes(
        r##"
[provider.anthropic]
config = { api_key = { secret = "anthropic" } }

[channel.libera]
component = "irc"
sandbox = { network = ["tcp:6697"] }
config = { server = "irc.libera.chat:6697", channels = ["#giles", "#rust"] }

[toolset.files]
command = "/bin/files"
args = ["/docs"]
env = { TOKEN = { secret = "files" } }
"##,
        "anthropic = \"one\"\nfiles = \"two\"\n",
    );
    assert_eq!(changed.0, base.0);
    assert_ne!(changed.1, base.1);
    assert_eq!(changed.2, base.2);
}

#[test]
fn an_empty_instance_table_has_the_empty_table_hash() {
    let config = Home::new(&format!("{MINIMAL}[channel.web]\n")).load_ok();
    assert_eq!(
        config.channels["web"].config_hash,
        ConfigHash::of(&toml::Table::new())
    );
}

#[test]
fn environments_default_and_take_their_keys() {
    let config = Home::new(&format!(
        "{MINIMAL}[environment.docker]\n\n\
         [environment.box]\ncomponent = \"docker\"\ndescription = \"A scratch box\"\n\
         stop_after = \"10m\"\ndelete_after = \"7d\"\nconfig = {{ network = \"none\" }}\n\
         sandbox = {{ unix = [\"/var/run/docker.sock\"] }}\n\n\
         [environment.far]\ncomponent = \"docker\"\naddress = \"http://127.0.0.1:9000\"\n"
    ))
    .load_ok();
    let docker = &config.environments["docker"];
    assert_eq!(docker.component, "docker");
    assert_eq!(docker.description, "");
    assert_eq!(docker.stop_after, DEFAULT_STOP_AFTER);
    assert_eq!(docker.stop_after, Duration::from_secs(30 * 60));
    assert_eq!(docker.delete_after, Duration::from_secs(30 * 24 * 3600));
    let EnvironmentRuntime::Plugin(launch) = &docker.runtime else {
        panic!("{docker:?}");
    };
    assert_eq!(launch.binary, "doozers-environment-docker");
    // The network is off by default: the plugin reaches its runtime over a Unix socket.
    assert_eq!(launch.sandbox.grants.network, NetworkGrant::None);

    let boxed = &config.environments["box"];
    assert_eq!(boxed.description, "A scratch box");
    assert_eq!(boxed.stop_after, Duration::from_secs(600));
    assert_eq!(boxed.delete_after, Duration::from_secs(7 * 24 * 3600));
    let EnvironmentRuntime::Plugin(launch) = &boxed.runtime else {
        panic!("{boxed:?}");
    };
    assert_eq!(
        launch.sandbox.grants.unix,
        [PathBuf::from("/var/run/docker.sock")]
    );
    assert!(matches!(
        config.environments["far"].runtime,
        EnvironmentRuntime::Remote(_)
    ));
}

#[test]
fn a_remote_environment_has_no_config() {
    let error = Home::new(&format!(
        "{MINIMAL}[environment.far]\naddress = \"http://127.0.0.1:9000\"\nconfig = {{ a = 1 }}\n"
    ))
    .load()
    .unwrap_err();
    assert_eq!(error.key.to_string(), "environment.far.config");
    assert!(
        error.reason.contains("configuration file of the plugin"),
        "{error}"
    );
    for bad in [
        "stop_after = \"0s\"",
        "delete_after = \"0s\"",
        "auth = { bearer = \"x\" }",
    ] {
        let error = Home::new(&format!("{MINIMAL}[environment.box]\n{bad}\n"))
            .load()
            .unwrap_err();
        assert!(
            error.key.to_string().starts_with("environment.box."),
            "{error}"
        );
    }
}

#[test]
fn agents_name_configured_environments() {
    let home = Home::new(&format!(
        "{MINIMAL}[provider.anthropic]\n\n[environment.box]\n"
    ));
    home.agent(
        "jeeves",
        "models = [\"anthropic/m\"]\nenvironments = [\"box\"]\n",
    );
    let config = home.load_ok();
    let environments = &config.agents[&agent_id("jeeves")].environments;
    assert_eq!(environments.len(), 1);
    assert_eq!(environments[0].as_str(), "box");

    home.agent(
        "jeeves",
        "models = [\"anthropic/m\"]\nenvironments = [\"box\", \"gone\"]\n",
    );
    let error = home.load().unwrap_err();
    assert_eq!(error.key.to_string(), "environments[1]");
    assert!(
        error.reason.contains("no environment instance \"gone\""),
        "{error}"
    );
    home.agent(
        "jeeves",
        "models = [\"anthropic/m\"]\nenvironments = [\"box\", \"box\"]\n",
    );
    assert!(home.load().unwrap_err().reason.contains("listed twice"));
}

#[test]
fn an_environment_plugin_may_read_its_binary_directory_but_not_write_or_use_sockets_there() {
    use std::os::unix::fs::PermissionsExt as _;
    let bin = tempfile::tempdir().unwrap();
    let binary = bin.path().join("doozers-environment-docker");
    std::fs::write(&binary, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::ffi::OsString::from(bin.path());
    let env = move |name: &str| (name == "PATH").then(|| path.clone());
    let load = |grant: &str| {
        let home = Home::new(&format!(
            "{MINIMAL}[environment.docker]\nsandbox = {{ {grant} }}\n"
        ));
        Config::load_with(
            &home.root,
            &LoadOptions {
                env: &env,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
    };
    let dir = bin.path().display();
    let config = load(&format!(
        "read = [\"{dir}\"], unix = [\"/var/run/docker.sock\"]"
    ))
    .unwrap();
    assert_eq!(
        config.environments["docker"].component, "docker",
        "{config:?}"
    );
    for key in ["write", "unix"] {
        let error = load(&format!("{key} = [\"{dir}\"]")).unwrap_err();
        assert_eq!(
            error.key.to_string(),
            format!("environment.docker.sandbox.{key}[0]")
        );
        assert!(
            error
                .reason
                .contains("directory of environment docker's plugin"),
            "{error}"
        );
    }
}
