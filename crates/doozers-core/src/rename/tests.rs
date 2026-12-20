//! The per-kind instance renames (`doozers environment rename` and `doozers toolset rename`), against temporary data
//! roots and databases.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

use doozers_store::{
    InboxState, InstanceRows, NewInboxEvent, NewOutbox, OutboxTarget, SessionKey, SessionKind,
};
use doozers_store::{Store, UsageRecord};
use doozers_types::{AgentId, ConversationId, EventId, NativeId, UserId};
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::config::{Config, LoadOptions};

const DOOZERS_TOML: &str = r##"# My Doozers
[owner]
identities = ["irc:libera:account:me"]

[provider.anthropic]

[provider.ollama]
component = "openai"

# The Libera network.
[channel.libera]
component = "irc"
unsandboxed = true
config = { server = "irc.libera.chat" }

[channel.web]

[environment.libera]
component = "docker"
unsandboxed = true

[toolset.github]
command = "/bin/github"
"##;

const JEEVES: &str = r##"models = ["ollama/qwen3:8b", "anthropic/claude"]
tools = ["github__*", "memory*"]
ask = ["github__create_issue"]
"##;

const BUNTER: &str = "models = [\"anthropic/claude\"]\n";

fn env(_: &str) -> Option<OsString> {
    None
}

/// A data root with a database and the lock a rename needs.
struct Home {
    dir: TempDir,
    root: DataRoot,
    store: Store,
    lock: InstanceLock,
}

impl Home {
    async fn new(doozers_toml: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = DataRoot::new(dir.path(), Path::new("/tmp")).unwrap();
        fs::create_dir_all(root.run_dir()).unwrap();
        fs::create_dir_all(root.data_dir()).unwrap();
        let lock = InstanceLock::acquire(&root).unwrap();
        let store = Store::open(root.database_file()).await.unwrap();
        let home = Self {
            dir,
            root,
            store,
            lock,
        };
        home.write("doozers.toml", doozers_toml);
        home
    }

    /// A home with everything a rename touches, under the names `libera`, `ollama`, `github`.
    async fn populated() -> Self {
        let home = Self::new(DOOZERS_TOML).await;
        home.write("agents/jeeves/agent.toml", JEEVES);
        home.write("agents/bunter/agent.toml", BUNTER);
        home.write("data/channel/libera/state.json", "{\"cursor\": 7}");
        home.write("data/environment/libera/state.json", "{\"cursor\": 8}");
        home.write("data/toolset/github/token-cache", "x");
        home.write("cache/describe/channel/libera.json", "{}");
        home.write("cache/describe/environment/libera.json", "{}");
        home.write("cache/toolsets/github.json", "{}");
        home.write("run/pids/channel/libera.pid", "123\n");
        home.write("run/pids/environment/libera.pid", "124\n");
        home.seed("libera", "ollama").await;
        home
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.dir.path().join(relative)
    }

    fn write(&self, relative: &str, contents: &str) {
        let path = self.path(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn read(&self, relative: &str) -> String {
        fs::read_to_string(self.path(relative)).unwrap()
    }

    /// Rows of every table that names an instance: channel rows under `channel`, usage under
    /// `provider`, and a second channel `web` that must never move.
    async fn seed(&self, channel: &str, provider: &str) {
        let owner = UserId::new("owner").unwrap();
        for (name, conversation) in [(channel, "#giles"), (channel, "nick"), ("web", "chat-1")] {
            let key = SessionKey {
                agent: AgentId::new("jeeves").unwrap(),
                channel: name.into(),
                conversation: ConversationId::new(conversation).unwrap(),
            };
            let at = jiff::Timestamp::from_second(1_800_000_000).unwrap();
            self.store
                .open_session(key, SessionKind::Group, Some(owner.clone()), at)
                .await
                .unwrap();
        }
        for (instance, event) in [(channel, "e1"), (channel, "e2"), ("web", "e1")] {
            self.store
                .inbox_insert(NewInboxEvent {
                    instance: instance.into(),
                    event_id: EventId::new(event).unwrap(),
                    session: None,
                    user: None,
                    payload: json!({}),
                    state: InboxState::Done,
                    received_at: jiff::Timestamp::from_second(1_800_000_001).unwrap(),
                })
                .await
                .unwrap();
        }
        self.store
            .outbox_enqueue(NewOutbox {
                instance: channel.into(),
                target: OutboxTarget::Recipient(NativeId::new("irc:libera:account:me").unwrap()),
                kind: "notice".into(),
                user: None,
                payload: json!({"markdown": "hi"}),
                created_at: jiff::Timestamp::from_second(1_800_000_002).unwrap(),
                expires_at: jiff::Timestamp::from_second(1_800_090_000).unwrap(),
            })
            .await
            .unwrap();
        for name in [provider, "anthropic"] {
            self.store
                .record_usage(UsageRecord {
                    at: jiff::Timestamp::from_second(1_800_000_003).unwrap(),
                    provider: name.into(),
                    provider_instance: None,
                    model: "m".into(),
                    agent: AgentId::new("jeeves").unwrap(),
                    user: None,
                    session: None,
                    usage: Default::default(),
                    fallback: false,
                })
                .await
                .unwrap();
        }
    }

    async fn rename(&self, kind: Kind, old: &str, new: &str) -> Result<RenameReport, RenameError> {
        rename_instance(&self.root, &self.store, &self.lock, kind, old, new).await
    }

    fn load(&self) -> Config {
        Config::load_with(
            &self.root,
            &LoadOptions {
                env: &env,
                doozers_exe: None,
                ..LoadOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    async fn rows(&self) -> BTreeMap<String, InstanceRows> {
        all_instance_rows(&self.store).await.unwrap()
    }

    /// Everything a failed rename must leave alone: the file tree with contents, and the rows.
    async fn snapshot(&self) -> (BTreeMap<PathBuf, String>, BTreeMap<String, InstanceRows>) {
        fn walk(dir: &Path, root: &Path, out: &mut BTreeMap<PathBuf, String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let relative = path.strip_prefix(root).unwrap().to_owned();
                // The database and the lock file change on their own.
                let name = relative
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or_default();
                if name.starts_with("doozers.db") || name == "doozers.lock" {
                    continue;
                }
                if path.is_dir() {
                    out.insert(relative, "<dir>".into());
                    walk(&path, root, out);
                } else {
                    out.insert(relative, fs::read_to_string(&path).unwrap());
                }
            }
        }
        let mut files = BTreeMap::new();
        walk(self.dir.path(), self.dir.path(), &mut files);
        (files, self.rows().await)
    }
}

use std::fs;
use std::path::{Path, PathBuf};

/// Every name the database's rows use, whatever the kind, with how many rows use it.
async fn all_instance_rows(
    store: &Store,
) -> Result<BTreeMap<String, InstanceRows>, doozers_store::Error> {
    let mut names: BTreeMap<String, InstanceRows> = BTreeMap::new();
    for kind in Kind::ALL {
        for (name, rows) in store.instance_rows(kind).await? {
            let entry = names.entry(name).or_default();
            entry.sessions += rows.sessions;
            entry.inbox += rows.inbox;
            entry.outbox += rows.outbox;
            entry.workspaces += rows.workspaces;
            entry.usage += rows.usage;
        }
    }
    Ok(names)
}

/// An agent removed in the web UI is moved to `trash/agents/<agent>-<time>/`, outside `agents/`:
/// a rename doesn't read it, rewrite it, or move the group directories in it, and doesn't mind
/// that the agent is gone.
#[tokio::test]
async fn an_agent_removed_in_the_web_ui_is_left_alone_by_a_rename() {
    let home = docker_home().await;
    let agent = home.read("agents/jeeves/agent.toml");
    let trashed = home.path("trash/agents/jeeves-20261024T120000Z");
    fs::create_dir_all(trashed.parent().unwrap()).unwrap();
    fs::rename(home.path("agents/jeeves"), &trashed).unwrap();

    let report = home
        .rename(Kind::Environment, "docker", "sandbox")
        .await
        .unwrap();
    assert!(report.agent_files.is_empty(), "{:?}", report.agent_files);
    assert_eq!(
        fs::read_to_string(trashed.join("agent.toml")).unwrap(),
        agent,
        "the trashed copy still says docker"
    );
    assert_eq!(home.read("agents/bunter/agent.toml"), BUNTER);
    assert!(
        home.load()
            .agents
            .contains_key(&AgentId::new("bunter").unwrap())
    );

    // Nothing in `agents/` at all is fine too.
    fs::remove_dir_all(home.path("agents")).unwrap();
    home.rename(Kind::Environment, "libera", "oftc")
        .await
        .unwrap();
    assert!(trashed.join("agent.toml").is_file());
}

/// A home with an environment `docker` that jeeves lists, next to everything `populated` has.
async fn docker_home() -> Home {
    let home = Home::populated().await;
    home.write(
        "doozers.toml",
        &format!("{DOOZERS_TOML}\n[environment.docker]\nunsandboxed = true\n"),
    );
    home.write(
        "agents/jeeves/agent.toml",
        &format!("{JEEVES}environments = [\"docker\"]\n"),
    );
    home
}

#[tokio::test]
async fn renaming_an_environment_rewrites_the_agents_lists_and_moves_its_directory() {
    let doozers = DOOZERS_TOML.to_owned()
        + "\n# Where the agent works.\n[environment.docker]\nunsandboxed = true\n\
           description = \"scratch\"\n\n[environment.other]\n";
    let home = Home::new(&doozers).await;
    home.write(
        "agents/jeeves/agent.toml",
        &format!("{JEEVES}environments = [\"docker\", \"other\"]\n"),
    );
    home.write("agents/bunter/agent.toml", BUNTER);
    home.write("data/environment/docker/state.json", "{}");
    home.write("data/channel/docker/state.json", "another kind");
    home.write("cache/describe/environment/docker.json", "{}");
    home.write("run/pids/environment/docker.pid", "123\n");
    let report = home
        .rename(Kind::Environment, "docker", "sandbox")
        .await
        .unwrap();

    assert_eq!(report.kind, Kind::Environment);
    assert!(report.config_table);
    assert_eq!(report.agent_files.len(), 1);
    assert_eq!(report.agent_files[0].1, 1);
    assert_eq!(
        home.read("agents/jeeves/agent.toml"),
        format!("{JEEVES}environments = [\"sandbox\", \"other\"]\n")
    );
    assert_eq!(home.read("agents/bunter/agent.toml"), BUNTER);
    assert!(home.path("data/environment/sandbox/state.json").is_file());
    assert!(!home.path("data/environment/docker").exists());
    // The same name of another kind is another instance.
    assert!(home.path("data/channel/docker/state.json").is_file());
    assert!(
        home.path("cache/describe/environment/sandbox.json")
            .is_file()
    );
    assert!(home.path("run/pids/environment/sandbox.pid").is_file());
    let text = home.read("doozers.toml");
    // The component is kept, and the comment stays with the table.
    assert!(text.contains("# Where the agent works.\n[environment.sandbox]\n"));
    assert!(text.contains("component = \"docker\""));
    assert!(!text.contains("[environment.docker]"));
    let config = home.load();
    assert_eq!(config.environments["sandbox"].component, "docker");
    let environments = &config.agents[&AgentId::new("jeeves").unwrap()].environments;
    assert_eq!(environments[0].as_str(), "sandbox");
}

/// A workspace of `environment` owned by the conversation `conversation` on `channel`.
async fn seed_workspace(home: &Home, environment: &str, channel: &str) {
    let record = home
        .store
        .workspace_insert(doozers_store::NewWorkspace {
            id: doozers_types::WorkspaceId::new("ws-1").unwrap(),
            environment: environment.to_owned(),
            owner: doozers_store::WorkspaceOwner::Conversation {
                agent: AgentId::new("jeeves").unwrap(),
                channel: channel.to_owned(),
                conversation: ConversationId::new("#giles").unwrap(),
                user: Some(UserId::new("owner").unwrap()),
            },
            options: json!({"image": "alpine"}),
            key_user: None,
            now: jiff::Timestamp::from_second(1_800_000_000).unwrap(),
        })
        .await
        .unwrap();
    home.store
        .workspace_activate(&record.id, "alpine", "/work", "files persist")
        .await
        .unwrap();
}

#[tokio::test]
async fn renaming_an_environment_keeps_its_workspaces_attached() {
    let doozers = DOOZERS_TOML.to_owned() + "\n[environment.docker]\nunsandboxed = true\n";
    let home = Home::new(&doozers).await;
    home.write("agents/jeeves/agent.toml", JEEVES);
    seed_workspace(&home, "docker", "libera").await;

    let report = home
        .rename(Kind::Environment, "docker", "sandbox")
        .await
        .unwrap();
    assert_eq!(report.rows.workspaces, 1);
    assert!(home.store.workspaces_of("docker").await.unwrap().is_empty());
    let moved = home.store.workspaces_of("sandbox").await.unwrap();
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].state, doozers_store::WorkspaceState::Active);
    assert_eq!(moved[0].options, json!({"image": "alpine"}));
    // The channel the conversation is on isn't the environment's business.
    assert_eq!(home.rows().await["libera"].workspaces, 1);
}

/// Runs a rename that must be refused and checks that it changed nothing.
async fn refused(home: &Home, kind: Kind, old: &str, new: &str) -> RenameError {
    let before = home.snapshot().await;
    let err = home.rename(kind, old, new).await.unwrap_err();
    assert_eq!(home.snapshot().await, before, "{err}");
    err
}

/// Each kind has its own names: a name that only another kind has in `doozers.toml` is not an
/// instance of the command's kind.
#[tokio::test]
async fn a_name_only_another_kind_has_is_an_unknown_instance() {
    let home = Home::populated().await;

    for old in ["ollama", "github", "web"] {
        let err = refused(&home, Kind::Environment, old, "fresh").await;
        assert!(
            matches!(
                &err,
                RenameError::UnknownInstance {
                    kind: Kind::Environment,
                    ..
                }
            ),
            "{old}: {err}"
        );
    }
}

/// The error says what the name lacks for the command's kind. Only an environment has a command,
/// so there is never another kind's command to point at.
#[tokio::test]
async fn an_unknown_instance_says_where_the_name_is_configured() {
    let home = Home::populated().await;

    let message = refused(&home, Kind::Environment, "github", "fresh")
        .await
        .to_string();
    assert_eq!(
        message,
        "no environment named \"github\": doozers.toml has no `[environment.github]` table and \
         there is no environment data under that name (no database rows, no directory under \
         data/environment/)"
    );
}

/// An environment rename of a name that a provider, a channel, and a toolset share moves the
/// environment's table, rows, directories, files, and references, and nothing of the other three.
#[tokio::test]
async fn renaming_one_kinds_instance_leaves_the_same_name_of_the_other_kinds_alone() {
    const SHARED: &str = r##"[owner]
identities = ["web:owner"]

[provider.aperture]
component = "openai"

[channel.aperture]
component = "irc"
unsandboxed = true

[environment.aperture]
component = "docker"
unsandboxed = true

[toolset.aperture]
command = "/bin/aperture"
"##;
    const AGENT: &str = "models = [\"aperture/gpt\"]\n\
                         environments = [\"aperture\"]\n\
                         tools = [\"aperture__*\"]\n";
    let home = Home::new(SHARED).await;
    home.write("agents/jeeves/agent.toml", AGENT);
    for kind in ["provider", "channel", "environment", "toolset"] {
        home.write(&format!("data/{kind}/aperture/state"), kind);
        home.write(&format!("run/pids/{kind}/aperture.pid"), "123\n");
        home.write(&format!("cache/describe/{kind}/aperture.json"), "{}");
    }
    home.seed("aperture", "aperture").await;

    home.rename(Kind::Environment, "aperture", "sandbox")
        .await
        .unwrap();
    let doozers = home.read("doozers.toml");
    assert!(doozers.contains("[provider.aperture]"), "{doozers}");
    assert!(doozers.contains("[channel.aperture]"), "{doozers}");
    assert!(doozers.contains("[toolset.aperture]"), "{doozers}");
    assert!(doozers.contains("[environment.sandbox]"), "{doozers}");
    // Only the environments list is the environment's.
    assert_eq!(
        home.read("agents/jeeves/agent.toml"),
        AGENT.replace(
            "environments = [\"aperture\"]",
            "environments = [\"sandbox\"]"
        )
    );
    assert_eq!(home.read("data/environment/sandbox/state"), "environment");
    for kind in ["provider", "channel", "toolset"] {
        assert_eq!(home.read(&format!("data/{kind}/aperture/state")), kind);
        assert!(
            home.path(&format!("run/pids/{kind}/aperture.pid"))
                .is_file()
        );
        assert!(
            home.path(&format!("cache/describe/{kind}/aperture.json"))
                .is_file()
        );
    }
    assert!(home.path("run/pids/environment/sandbox.pid").is_file());
    assert!(
        home.path("cache/describe/environment/sandbox.json")
            .is_file()
    );
    let channels = home.store.instance_rows(Kind::Channel).await.unwrap();
    assert_eq!(channels["aperture"].sessions, 2);
    let usage = home.store.instance_rows(Kind::Provider).await.unwrap();
    assert_eq!(usage["aperture"].usage, 1);
    let config = home.load();
    assert!(config.providers.contains_key("aperture"));
    assert!(config.channels.contains_key("aperture"));
    assert!(config.environments.contains_key("sandbox"));
}

/// A remote plugin's connection credentials, the `plugins` row and the secrets at
/// `plugins/<kind>/<name>/...`, move with its name.
async fn seed_credentials(home: &Home, kind: Kind, name: &str) -> crate::secrets::LocalSecrets {
    use crate::secrets::{KeyFile, LocalSecrets, SecretPath, SecretProvider};
    let secrets = LocalSecrets::open(
        home.store.clone(),
        &KeyFile::new(&home.root, &home.root.secret_key_file()),
        std::sync::Arc::new(crate::sessions::SystemClock),
    )
    .await
    .unwrap();
    secrets
        .put(
            &SecretPath::new(format!("plugins/{kind}/{name}/bearer-token")).unwrap(),
            &crate::config::Secret::new("tok-1"),
            None,
        )
        .await
        .unwrap();
    home.store
        .plugin_set(kind, name, r#"{"auth":"bearer"}"#, Timestamp::now())
        .await
        .unwrap();
    secrets
}

async fn secret_paths(secrets: &crate::secrets::LocalSecrets) -> Vec<String> {
    use crate::secrets::SecretProvider;
    secrets
        .list(None)
        .await
        .unwrap()
        .into_iter()
        .map(|secret| secret.path.to_string())
        .collect()
}

#[tokio::test]
async fn a_remote_plugins_connection_credentials_move_with_its_name() {
    let doozers =
        DOOZERS_TOML.to_owned() + "\n[environment.docker]\naddress = \"http://127.0.0.1:1\"\n";
    let home = Home::new(&doozers).await;
    home.write("agents/jeeves/agent.toml", JEEVES);
    home.write("agents/bunter/agent.toml", BUNTER);
    let secrets = seed_credentials(&home, Kind::Environment, "libera").await;
    seed_credentials(&home, Kind::Environment, "docker").await;
    // Another plugin's, and the other kind's of the same name, stay.
    home.store
        .plugin_set(Kind::Channel, "libera", "{}", Timestamp::now())
        .await
        .unwrap();

    let report = home
        .rename(Kind::Environment, "libera", "libera-chat")
        .await
        .unwrap();
    assert!(report.plugin_credentials);
    assert!(
        home.store
            .plugin(Kind::Environment, "libera")
            .await
            .unwrap()
            .is_none()
    );
    let moved = home
        .store
        .plugin(Kind::Environment, "libera-chat")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.connection, r#"{"auth":"bearer"}"#);
    assert!(
        home.store
            .plugin(Kind::Channel, "libera")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        secret_paths(&secrets).await,
        [
            "plugins/environment/docker/bearer-token",
            "plugins/environment/libera-chat/bearer-token"
        ]
    );

    let report = home
        .rename(Kind::Environment, "docker", "sandbox")
        .await
        .unwrap();
    assert!(report.plugin_credentials);
    assert!(
        home.store
            .plugin(Kind::Environment, "sandbox")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        secret_paths(&secrets).await,
        [
            "plugins/environment/libera-chat/bearer-token",
            "plugins/environment/sandbox/bearer-token"
        ]
    );
    use crate::secrets::{SecretPath, SecretProvider};
    let value = secrets
        .get(&SecretPath::new("plugins/environment/sandbox/bearer-token").unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(value.expose(), "tok-1");
}

#[tokio::test]
async fn a_rename_that_fails_puts_the_credentials_back() {
    let home = Home::populated().await;
    let secrets = seed_credentials(&home, Kind::Environment, "libera").await;
    // `doozers.toml` is rewritten after the credentials moved; a read-only data root makes that
    // fail.
    fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
    if fs::File::create(home.path("probe")).is_ok() {
        fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let err = home
        .rename(Kind::Environment, "libera", "libera-chat")
        .await
        .unwrap_err();
    fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(err, RenameError::Failed { .. }), "{err}");
    assert!(
        home.store
            .plugin(Kind::Environment, "libera")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        home.store
            .plugin(Kind::Environment, "libera-chat")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        secret_paths(&secrets).await,
        ["plugins/environment/libera/bearer-token"]
    );
}

#[tokio::test]
async fn a_rename_never_merges_two_plugins_credentials() {
    let home = Home::populated().await;
    seed_credentials(&home, Kind::Environment, "libera").await;
    home.store
        .plugin_set(Kind::Environment, "libera-chat", "{}", Timestamp::now())
        .await
        .unwrap();
    let err = home
        .rename(Kind::Environment, "libera", "libera-chat")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("connection credentials"), "{err}");
    assert!(
        home.store
            .plugin(Kind::Environment, "libera")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_new_name_that_already_has_data_is_refused() {
    let home = Home::populated().await;
    // Database rows under the new name, from an instance that was removed.
    seed_workspace(&home, "old-env", "web").await;
    let err = refused(&home, Kind::Environment, "libera", "old-env").await;
    assert!(
        matches!(&err, RenameError::NewHasData { what, .. } if what.contains("workspaces")),
        "{err}"
    );
    assert!(err.to_string().contains("never merges"), "{err}");

    // Only a directory under the new name.
    home.write("data/environment/leftover/x", "1");
    let err = refused(&home, Kind::Environment, "libera", "leftover").await;
    assert!(
        matches!(&err, RenameError::NewHasData { what, .. } if what.contains("leftover")),
        "{err}"
    );
}

#[tokio::test]
async fn a_directory_at_the_target_of_a_move_is_refused() {
    // `libera` is mid-way through a previous rename (rows still old), but this time the same
    // directory exists on both sides: moving would overwrite or merge.
    let home = Home::populated().await;
    home.write("data/environment/libera-chat/other.json", "{}");
    let err = refused(&home, Kind::Environment, "libera", "libera-chat").await;
    assert!(matches!(err, RenameError::NewHasData { .. }), "{err}");
}

#[test]
fn a_commit_failure_is_a_failed_step_unless_nothing_was_done() {
    let store_error = || doozers_store::Error::NotFound("x".into());
    assert!(matches!(
        store_failure(store_error(), false, Vec::new()),
        RenameError::Store(_)
    ));
    // The commit failed after the files changed and were undone: the files were touched.
    let err = store_failure(store_error(), true, Vec::new());
    assert!(
        matches!(&err, RenameError::Failed { step, undo_errors, .. }
            if step.contains("committing") && undo_errors.is_empty()),
        "{err}"
    );
    assert!(err.to_string().contains("Nothing was changed"), "{err}");
    let err = store_failure(store_error(), true, vec!["restore a".into()]);
    assert!(err.to_string().contains("partly done"), "{err}");
}

#[tokio::test]
async fn unconfigured_data_needs_the_new_name_configured() {
    let home = Home::new("[owner]\nidentities = [\"web:owner\"]\n").await;
    home.write("data/environment/gone/x", "1");
    let err = refused(&home, Kind::Environment, "gone", "fresh").await;
    assert!(matches!(err, RenameError::NotConfigured { .. }), "{err}");
    assert!(err.to_string().contains("[environment.fresh]"), "{err}");
}

#[tokio::test]
async fn a_missing_or_broken_doozers_toml_is_refused() {
    let home = Home::populated().await;
    home.write("doozers.toml", "[environment.libera");
    let err = refused(&home, Kind::Environment, "libera", "libera-chat").await;
    assert!(matches!(err, RenameError::Edit { .. }), "{err}");
    assert!(err.to_string().contains("doozers.toml"), "{err}");

    fs::remove_file(home.path("doozers.toml")).unwrap();
    let err = refused(&home, Kind::Environment, "libera", "libera-chat").await;
    assert!(matches!(err, RenameError::Io { .. }), "{err}");

    // An agent.toml that isn't TOML blocks a rename before anything moves.
    let home = docker_home().await;
    home.write("agents/bunter/agent.toml", "models = [");
    let err = refused(&home, Kind::Environment, "docker", "sandbox").await;
    assert!(
        matches!(&err, RenameError::Edit { path, .. } if path.ends_with("agents/bunter/agent.toml")),
        "{err}"
    );
}

#[tokio::test]
async fn a_quoted_table_key_and_its_sub_tables_are_renamed() {
    // The sub-table `libera.extra` must follow its parent.
    let home = Home::populated().await;
    home.write(
        "doozers.toml",
        &DOOZERS_TOML.replace(
            "[environment.libera]",
            "[environment.\"libera\"]\n[environment.libera.extra]",
        ),
    );
    // Quoted keys are fine and must still rename; the check is about the result, not the form.
    let report = home
        .rename(Kind::Environment, "libera", "libera-chat")
        .await
        .unwrap();
    assert!(report.config_table);
    assert!(
        home.read("doozers.toml")
            .contains("[environment.libera-chat.extra]")
    );
}

#[tokio::test]
async fn a_failing_step_undoes_the_steps_before_it() {
    let home = docker_home().await;
    // Rewriting `agents/jeeves/agent.toml` works; `agents/zed/agent.toml` is in a directory the
    // rename can't write to.
    home.write("agents/zed/agent.toml", "environments = [\"docker\"]\n");
    let zed = home.path("agents/zed");
    fs::set_permissions(&zed, fs::Permissions::from_mode(0o500)).unwrap();
    let writable_anyway = fs::File::create(zed.join("probe")).is_ok();
    if writable_anyway {
        // Running as root: permissions don't stop us, so this failure can't be provoked.
        fs::set_permissions(&zed, fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }

    let before = home.snapshot().await;
    let err = home
        .rename(Kind::Environment, "docker", "sandbox")
        .await
        .unwrap_err();
    fs::set_permissions(&zed, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        matches!(&err, RenameError::Failed { undo_errors, .. } if undo_errors.is_empty()),
        "{err}"
    );
    assert!(err.to_string().contains("Nothing was changed"), "{err}");
    assert!(
        matches!(&err, RenameError::Failed { step, .. } if step.contains("zed")),
        "{err}"
    );
    assert_eq!(home.snapshot().await, before);
}

#[test]
fn the_journal_takes_back_files_and_moves_in_reverse() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("a.toml");
    fs::write(&file, "old text").unwrap();
    let from = dir.path().join("from");
    fs::create_dir(&from).unwrap();
    fs::write(from.join("x"), "x").unwrap();
    let to = dir.path().join("to");
    let missing = dir.path().join("missing");

    let plan = Plan {
        files: vec![StagedFile {
            path: file.clone(),
            original: "old text".into(),
            text: "new text".into(),
            changes: 1,
        }],
        moves: vec![
            Move {
                from: from.clone(),
                to: to.clone(),
            },
            // The second move can't happen: its source isn't there.
            Move {
                from: missing.clone(),
                to: dir.path().join("elsewhere"),
            },
        ],
        agent_files: Vec::new(),
        config_table: true,
    };
    let journal = Journal::default();
    let (step, _) = plan.apply(&journal).unwrap_err();
    assert!(step.contains("missing"), "{step}");
    assert_eq!(fs::read_to_string(&file).unwrap(), "new text");
    assert!(to.join("x").is_file());

    assert!(journal.undo().is_empty());
    assert_eq!(fs::read_to_string(&file).unwrap(), "old text");
    assert!(from.join("x").is_file());
    assert!(!to.exists());
    // Undoing twice has nothing left to do.
    assert!(journal.undo().is_empty());
}

#[test]
fn undo_reports_what_it_could_not_take_back() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::default();
    journal.push(Applied::Move {
        from: dir.path().join("a"),
        to: dir.path().join("b"),
    });
    let errors = journal.undo();
    assert_eq!(errors.len(), 1);
    assert!(errors[0].contains("move"), "{errors:?}");
    let message = RenameError::Failed {
        step: "moving a".into(),
        error: "boom".into(),
        undo_errors: errors,
    }
    .to_string();
    assert!(message.contains("partly done"), "{message}");
}

/// Names that nothing configures keep their rows and directories without keeping Doozers from
/// starting, whatever is configured next to them.
#[tokio::test]
async fn the_runtime_starts_when_an_unconfigured_name_still_has_data() {
    use crate::runtime::Runtime;

    let by_hand = "[owner]\nidentities = [\"web:owner\"]\n[channel.libera-chat]\n\
                   component = \"irc\"\nunsandboxed = true\n";
    let home = Home::new(by_hand).await;
    home.write("data/channel/libera/state.json", "{}");
    home.seed("libera", "anthropic").await;
    Runtime::start(home.root.clone(), Arc::new(home.load()))
        .await
        .unwrap();
    assert_eq!(home.rows().await["libera"].sessions, 2);
    assert!(home.path("data/channel/libera/state.json").is_file());
}

/// Per-instance state is keyed by kind: renaming an environment moves its own files and leaves a
/// toolset's or provider's (or a channel's) files of the same name where they are.
#[tokio::test]
async fn a_rename_leaves_the_files_other_kinds_keep_under_the_same_name() {
    let home = Home::populated().await;
    home.write("data/toolset/libera/x", "1");
    home.write("data/provider/libera/y", "2");
    home.write("cache/describe/provider/libera.json", "{}");
    home.write("cache/toolsets/libera.json", "{}");
    home.write("run/pids/toolset/libera.pid", "9\n");

    home.rename(Kind::Environment, "libera", "libera-chat")
        .await
        .unwrap();

    assert!(
        home.path("data/environment/libera-chat/state.json")
            .is_file()
    );
    assert!(
        home.path("cache/describe/environment/libera-chat.json")
            .is_file()
    );
    assert!(home.path("run/pids/environment/libera-chat.pid").is_file());
    for kept in [
        "data/channel/libera/state.json",
        "cache/describe/channel/libera.json",
        "run/pids/channel/libera.pid",
        "data/toolset/libera/x",
        "data/provider/libera/y",
        "cache/describe/provider/libera.json",
        "cache/toolsets/libera.json",
        "run/pids/toolset/libera.pid",
    ] {
        assert!(home.path(kept).is_file(), "{kept}");
    }
}

/// A provider is a database row that the web UI renames while Doozers runs, so no offline command
/// renames one.
#[tokio::test]
async fn a_provider_is_not_renamed_here() {
    let home = Home::populated().await;
    let err = refused(&home, Kind::Provider, "ollama", "local").await;
    assert!(matches!(err, RenameError::Provider), "{err}");
}

/// A toolset is a database row that the web UI renames while Doozers runs, so no offline command
/// renames one.
#[tokio::test]
async fn a_toolset_is_not_renamed_here() {
    let home = Home::populated().await;
    let err = refused(&home, Kind::Toolset, "github", "gh").await;
    assert!(matches!(err, RenameError::Toolset), "{err}");
    assert!(err.to_string().contains("MCP servers page"), "{err}");
}
