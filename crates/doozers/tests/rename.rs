//! End-to-end tests of `doozers environment rename` with Doozers stopped, running the real binary
//! on a temporary data root with a populated database. The toolset command with Doozers running is
//! tested with a real daemon in `serve.rs`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use doozers_core::admin::InstanceLock;
use doozers_core::config::Kind;
use doozers_core::paths::DataRoot;
use doozers_store::{JournalMode, OpenOptions, Store, UsageRecord};
use doozers_types::AgentId;

const DOOZERS_TOML: &str = r#"# Doozers
[owner]
identities = ["irc:libera:account:me"]

[provider.anthropic]

# A sandbox.
[environment.libera]
component = "docker"
unsandboxed = true

# A local server.
[toolset.github]
command = "/bin/github"
"#;

const AGENT_TOML: &str = "models = [\"anthropic/claude\"]\n\
                          tools = [\"github__*\", \"notes__*\"]\n\
                          ask = [\"notes__delete\"]\n";

/// A stored toolset: a remote server, with no table in `doozers.toml`.
const NOTES_SPEC: &str = r#"{ "url": "https://notes.example.com/mcp" }"#;

/// A data root with one agent, an environment named `libera` with a data directory, a provider
/// `anthropic` with a usage row, a `github` toolset in `doozers.toml`, and a stored toolset
/// `notes`.
async fn populated(dir: &Path) -> DataRoot {
    let root = DataRoot::new(dir, Path::new("/tmp")).unwrap();
    fs::create_dir_all(root.run_dir()).unwrap();
    fs::create_dir_all(root.data_dir()).unwrap();
    fs::write(root.config_file(), DOOZERS_TOML).unwrap();
    let agent = dir.join("agents/jeeves");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("agent.toml"), AGENT_TOML).unwrap();
    let plugin_data = root.plugin_data_dir(Kind::Environment, "libera").unwrap();
    fs::create_dir_all(&plugin_data).unwrap();
    fs::write(plugin_data.join("state.json"), "{\"cursor\": 7}").unwrap();
    let toolset_data = root.plugin_data_dir(Kind::Toolset, "github").unwrap();
    fs::create_dir_all(&toolset_data).unwrap();
    fs::write(toolset_data.join("cache"), "x").unwrap();

    let store = Store::open(root.database_file()).await.unwrap();
    record_usage(&store, "anthropic").await;
    store
        .toolset_insert("notes", NOTES_SPEC, jiff::Timestamp::now())
        .await
        .unwrap();
    root
}

/// One request of `provider` in the usage table.
async fn record_usage(store: &Store, provider: &str) {
    store
        .record_usage(UsageRecord {
            at: jiff::Timestamp::from_second(1_800_000_003).unwrap(),
            provider: provider.into(),
            provider_instance: None,
            model: "claude".into(),
            agent: AgentId::new("jeeves").unwrap(),
            user: None,
            session: None,
            usage: Default::default(),
            fallback: false,
        })
        .await
        .unwrap();
}

fn doozers(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_doozers"))
        .args(args)
        .arg("--home")
        .arg(home)
        .env_remove("DOOZERS_HOME")
        .env_remove("RUST_LOG")
        .env("DOOZERS_LOG", "warn")
        .output()
        .unwrap()
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn read(root: &DataRoot, relative: &str) -> String {
    fs::read_to_string(root.root().join(relative)).unwrap()
}

#[tokio::test]
async fn environment_rename_moves_the_data_and_prints_what_it_did() {
    let dir = tempfile::tempdir().unwrap();
    let root = populated(dir.path()).await;

    let output = doozers(
        dir.path(),
        &["environment", "rename", "libera", "libera-chat"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.contains("Renamed environment instance \"libera\" to \"libera-chat\"."),
        "{out}"
    );
    assert!(out.contains("0 workspaces"), "{out}");
    assert!(
        out.contains("[environment.libera] -> [environment.libera-chat]"),
        "{out}"
    );

    let config = fs::read_to_string(root.config_file()).unwrap();
    assert!(
        config.contains("# A sandbox.\n[environment.libera-chat]"),
        "{config}"
    );
    let moved = root
        .plugin_data_dir(Kind::Environment, "libera-chat")
        .unwrap()
        .join("state.json");
    assert_eq!(fs::read_to_string(moved).unwrap(), "{\"cursor\": 7}");
    assert!(
        !root
            .plugin_data_dir(Kind::Environment, "libera")
            .unwrap()
            .exists()
    );
}

/// A toolset is renamed through the running daemon, so with Doozers stopped the command says to
/// start it and changes nothing.
#[tokio::test]
async fn toolset_rename_needs_a_running_doozers() {
    let dir = tempfile::tempdir().unwrap();
    let root = populated(dir.path()).await;

    for (old, new) in [("github", "gh"), ("notes", "memos")] {
        let output = doozers(dir.path(), &["toolset", "rename", old, new]);
        assert!(!output.status.success(), "{old}");
        assert!(
            stderr(&output).contains("start it with `doozers serve`"),
            "{old}: {}",
            stderr(&output)
        );
    }

    assert_eq!(read(&root, "doozers.toml"), DOOZERS_TOML);
    assert_eq!(read(&root, "agents/jeeves/agent.toml"), AGENT_TOML);
    assert!(
        root.plugin_data_dir(Kind::Toolset, "github")
            .unwrap()
            .join("cache")
            .is_file()
    );
    let store = Store::open(root.database_file()).await.unwrap();
    assert_eq!(store.toolsets().await.unwrap()[0].name, "notes");
}

/// Each command moves what its kind keys and leaves what another kind of the same name keeps:
/// the name is what the command's kind makes of it.
#[tokio::test]
async fn a_rename_leaves_what_another_kind_keeps_under_the_same_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = populated(dir.path()).await;
    // What removed instances of the other kinds named `libera` left behind.
    for kind in [Kind::Provider, Kind::Toolset, Kind::Channel] {
        let left = root.plugin_data_dir(kind, "libera").unwrap();
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("left"), "behind").unwrap();
    }
    let store = Store::open(root.database_file()).await.unwrap();
    record_usage(&store, "libera").await;
    drop(store);

    let output = doozers(
        dir.path(),
        &["environment", "rename", "libera", "libera-chat"],
    );
    assert!(output.status.success(), "{}", stderr(&output));

    for kind in [Kind::Provider, Kind::Toolset, Kind::Channel] {
        let left = root.plugin_data_dir(kind, "libera").unwrap();
        assert_eq!(fs::read_to_string(left.join("left")).unwrap(), "behind");
        assert!(!root.plugin_data_dir(kind, "libera-chat").unwrap().exists());
    }
    assert!(
        root.plugin_data_dir(Kind::Environment, "libera-chat")
            .unwrap()
            .join("state.json")
            .is_file()
    );
    let store = Store::open(root.database_file()).await.unwrap();
    let providers = store.instance_rows(Kind::Provider).await.unwrap();
    assert_eq!(providers["libera"].usage, 1);
    assert!(!providers.contains_key("libera-chat"));
}

/// What a fresh connection finds recorded in the database file: WAL, or else `delete`.
fn recorded_journal_mode(root: &DataRoot) -> String {
    rusqlite::Connection::open(root.database_file())
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap()
}

/// The rename runs without loading the configuration, so it can't know the `journal_mode` the
/// daemon uses; it must leave the database in the mode it is in, which is what a data root on a
/// file system without WAL needs.
#[tokio::test]
async fn rename_leaves_the_database_in_the_journal_mode_it_is_in() {
    for mode in [JournalMode::Wal, JournalMode::Delete] {
        let dir = tempfile::tempdir().unwrap();
        let root = populated(dir.path()).await;
        drop(
            Store::open_with(root.database_file(), OpenOptions::new().journal_mode(mode))
                .await
                .unwrap(),
        );
        let recorded = if mode == JournalMode::Wal {
            "wal"
        } else {
            "delete"
        };
        assert_eq!(recorded_journal_mode(&root), recorded);

        let output = doozers(
            dir.path(),
            &["environment", "rename", "libera", "libera-chat"],
        );
        assert!(output.status.success(), "{mode}: {}", stderr(&output));
        assert_eq!(recorded_journal_mode(&root), recorded, "{mode}");
        for suffix in ["-wal", "-journal"] {
            let mut name = root.database_file().into_os_string();
            name.push(suffix);
            assert!(!Path::new(&name).exists(), "{mode}: {suffix} left behind");
        }
        let store = Store::open_with(root.database_file(), OpenOptions::new().journal_mode(mode))
            .await
            .unwrap();
        // The rename went through: the usage row of the provider is still there.
        assert_eq!(
            store.instance_rows(Kind::Provider).await.unwrap()["anthropic"].usage,
            1
        );
    }
}

#[tokio::test]
async fn a_failed_rename_exits_nonzero_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let root = populated(dir.path()).await;

    for (args, reason) in [
        (
            ["environment", "rename", "nothing", "other"],
            "no environment named \"nothing\"",
        ),
        (
            ["environment", "rename", "libera", "bad name"],
            "invalid instance name",
        ),
    ] {
        let output = doozers(dir.path(), &args);
        assert!(!output.status.success(), "{args:?}");
        assert!(stdout(&output).is_empty(), "{args:?}: {}", stdout(&output));
        assert!(
            stderr(&output).contains(reason),
            "{args:?}: {}",
            stderr(&output)
        );
    }

    assert_eq!(read(&root, "doozers.toml"), DOOZERS_TOML);
    assert_eq!(read(&root, "agents/jeeves/agent.toml"), AGENT_TOML);
    assert!(
        root.plugin_data_dir(Kind::Environment, "libera")
            .unwrap()
            .is_dir()
    );
}

/// The command says which kind to rename. A name that only another kind has in `doozers.toml` is
/// no instance of that kind, so the command refuses and nothing changes.
#[tokio::test]
async fn a_name_only_another_kind_has_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let root = populated(dir.path()).await;

    for (args, reason) in [
        (
            ["environment", "rename", "anthropic", "other"],
            "no environment named \"anthropic\"",
        ),
        (
            ["environment", "rename", "github", "other"],
            "no environment named \"github\"",
        ),
    ] {
        let output = doozers(dir.path(), &args);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr(&output).contains(reason),
            "{args:?}: {}",
            stderr(&output)
        );
    }

    assert_eq!(read(&root, "doozers.toml"), DOOZERS_TOML);
    assert_eq!(read(&root, "agents/jeeves/agent.toml"), AGENT_TOML);
}

const SHARED_DOOZERS_TOML: &str = r#"[owner]
identities = ["irc:libera:account:me"]

[provider.aperture]
component = "openai"

[channel.aperture]
component = "irc"
unsandboxed = true

[environment.aperture]
component = "docker"
unsandboxed = true
"#;

const SHARED_AGENT_TOML: &str = "models = [\"aperture/gpt\"]\n\
                                 environments = [\"aperture\"]\n";

/// A provider, a channel, and an environment all named `aperture`, each with data of its own: a
/// directory, and for the provider a usage row.
async fn shared(dir: &Path) -> DataRoot {
    let root = DataRoot::new(dir, Path::new("/tmp")).unwrap();
    fs::create_dir_all(root.run_dir()).unwrap();
    fs::create_dir_all(root.data_dir()).unwrap();
    fs::write(root.config_file(), SHARED_DOOZERS_TOML).unwrap();
    let agent = dir.join("agents/jeeves");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("agent.toml"), SHARED_AGENT_TOML).unwrap();
    for kind in Kind::ALL {
        let data = root.plugin_data_dir(kind, "aperture").unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(data.join("state"), kind.as_str()).unwrap();
    }
    let store = Store::open(root.database_file()).await.unwrap();
    record_usage(&store, "aperture").await;
    root
}

/// What the command renames is the environment's `aperture` alone: the other kinds keep their
/// tables, directories, rows, and the references to them.
#[tokio::test]
async fn the_command_renames_only_the_environment_of_a_shared_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = shared(dir.path()).await;
    let state = |kind: Kind, name: &str| root.plugin_data_dir(kind, name).unwrap().join("state");
    let usage = async |name: &str| {
        let store = Store::open(root.database_file()).await.unwrap();
        let rows = store.instance_rows(Kind::Provider).await.unwrap();
        rows.get(name).map(|rows| rows.usage)
    };

    let output = doozers(
        dir.path(),
        &["environment", "rename", "aperture", "sandbox"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let out = stdout(&output);
    assert!(
        out.contains("[environment.aperture] -> [environment.sandbox]"),
        "{out}"
    );
    let toml = read(&root, "doozers.toml");
    for table in [
        "[provider.aperture]",
        "[channel.aperture]",
        "[environment.sandbox]",
    ] {
        assert!(toml.contains(table), "{table}\n{toml}");
    }
    // Only the environments list is the environment's.
    assert_eq!(
        read(&root, "agents/jeeves/agent.toml"),
        "models = [\"aperture/gpt\"]\nenvironments = [\"sandbox\"]\n"
    );
    assert!(state(Kind::Environment, "sandbox").is_file());
    assert!(!state(Kind::Environment, "aperture").exists());
    assert!(state(Kind::Provider, "aperture").is_file());
    assert!(state(Kind::Channel, "aperture").is_file());
    assert!(state(Kind::Toolset, "aperture").is_file());
    assert_eq!(usage("aperture").await, Some(1));
}

#[tokio::test]
async fn a_running_core_blocks_the_environment_rename() {
    let dir = tempfile::tempdir().unwrap();
    let root = populated(dir.path()).await;
    let _daemon = InstanceLock::acquire(&root).unwrap();

    let args = ["environment", "rename", "libera", "libera-chat"];
    let output = doozers(dir.path(), &args);
    assert!(!output.status.success(), "{args:?}");
    assert!(
        stderr(&output).contains("already running"),
        "{args:?}: {}",
        stderr(&output)
    );
    let config = read(&root, "doozers.toml");
    assert!(config.contains("[environment.libera]"), "{config}");
}

/// A provider is renamed on the Model providers page of the web UI, and a channel on the Channels
/// page, with Doozers running.
#[test]
fn the_provider_and_channel_commands_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    for kind in ["provider", "channel"] {
        let output = doozers(dir.path(), &[kind, "rename", "libera", "other"]);
        assert!(!output.status.success());
        assert!(
            stderr(&output).contains(&format!("unrecognized subcommand '{kind}'")),
            "{}",
            stderr(&output)
        );
    }
}

#[test]
fn the_instance_command_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let output = doozers(dir.path(), &["instance", "rename", "libera", "libera-chat"]);
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("unrecognized subcommand 'instance'"),
        "{}",
        stderr(&output)
    );
}
