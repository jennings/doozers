//! The per-kind instance renames (`doozers channel rename` and the others), against temporary data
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

[toolset.github]
command = "/bin/github"

[[routes]]
channel = "libera"
agent = "jeeves"

[[routes]]
channel = "web"
agent = "jeeves"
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
        home.write("data/toolset/github/token-cache", "x");
        home.write("agents/jeeves/groups/libera/%23giles/MEMORY.md", "quiet");
        home.write(
            "agents/bunter/groups/web/chat-1/MEMORY.md",
            "other instance",
        );
        home.write("cache/describe/channel/libera.json", "{}");
        home.write("cache/toolsets/github.json", "{}");
        home.write("run/pids/channel/libera.pid", "123\n");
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

#[tokio::test]
async fn renaming_a_channel_moves_the_rows_the_directories_and_the_config_table() {
    let home = Home::populated().await;
    fs::set_permissions(home.path("doozers.toml"), fs::Permissions::from_mode(0o600)).unwrap();
    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();

    assert_eq!(report.kind, Kind::Channel);
    assert_eq!(
        (
            report.rows.sessions,
            report.rows.inbox,
            report.rows.outbox,
            report.rows.usage
        ),
        (2, 2, 1, 0)
    );
    assert!(report.config_table);
    assert_eq!(report.legacy_routes, 1);
    assert!(
        report.agent_files.is_empty(),
        "channels aren't named in agents"
    );

    // doozers.toml: the table, its comment, and the route; nothing else.
    assert_eq!(
        home.read("doozers.toml"),
        DOOZERS_TOML
            .replace("[channel.libera]", "[channel.libera-chat]")
            .replace("channel = \"libera\"", "channel = \"libera-chat\"")
    );
    let mode = fs::metadata(home.path("doozers.toml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // Directories and disposable per-instance files moved; other instances' didn't.
    assert_eq!(
        home.read("data/channel/libera-chat/state.json"),
        "{\"cursor\": 7}"
    );
    assert!(!home.path("data/channel/libera").exists());
    assert_eq!(
        home.read("agents/jeeves/groups/libera-chat/%23giles/MEMORY.md"),
        "quiet"
    );
    assert!(!home.path("agents/jeeves/groups/libera").exists());
    assert_eq!(
        home.read("agents/bunter/groups/web/chat-1/MEMORY.md"),
        "other instance"
    );
    assert!(home.path("data/toolset/github/token-cache").is_file());
    assert!(
        home.path("cache/describe/channel/libera-chat.json")
            .is_file()
    );
    assert_eq!(home.read("run/pids/channel/libera-chat.pid"), "123\n");
    assert!(report.moved.len() >= 4, "{:?}", report.moved);

    // Rows: the renamed instance has all of them; `web` and the providers kept theirs.
    let rows = home.rows().await;
    assert!(!rows.contains_key("libera"));
    assert_eq!(rows["libera-chat"].sessions, 2);
    assert_eq!(rows["libera-chat"].inbox, 2);
    assert_eq!(rows["libera-chat"].outbox, 1);
    assert_eq!(rows["web"].sessions, 1);
    assert_eq!(rows["ollama"].usage, 1);

    // The result is a configuration that loads, with the `[[routes]]` it still has (which Doozers
    // only imports or ignores) pointing at the new name.
    let config = home.load();
    assert!(config.channels.contains_key("libera-chat"));
    assert!(!config.channels.contains_key("libera"));
    assert_eq!(
        config.legacy_routes[0]["channel"].as_str(),
        Some("libera-chat")
    );
}

/// Stored routes (not the `[[routes]]` of doozers.toml): two for `channel`, one for `web`, one for
/// any channel; in that order.
async fn seed_routes(home: &Home, channel: &str) {
    for (name, agent) in [
        (Some(channel), "jeeves"),
        (Some("web"), "bunter"),
        (None, "jeeves"),
        (Some(channel), "bunter"),
    ] {
        home.store
            .route_insert(
                usize::MAX,
                doozers_store::NewRoute {
                    channel: name.map(str::to_owned),
                    kind: None,
                    conversation: None,
                    agent: AgentId::new(agent).unwrap(),
                },
            )
            .await
            .unwrap();
    }
}

async fn route_channels(home: &Home) -> Vec<Option<String>> {
    home.store
        .routes()
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.route.channel)
        .collect()
}

#[tokio::test]
async fn renaming_a_channel_moves_its_stored_routes_in_place() {
    let home = Home::populated().await;
    seed_routes(&home, "libera").await;
    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert_eq!(report.rows.routes, 2);
    // Same order, the other channel's route and the any-channel route untouched.
    assert_eq!(
        route_channels(&home).await,
        [
            Some("libera-chat".to_owned()),
            Some("web".to_owned()),
            None,
            Some("libera-chat".to_owned())
        ]
    );
    // The renamed configuration loads.
    home.load();
}

#[tokio::test]
async fn a_name_that_only_routes_use_can_be_renamed_once_its_new_name_is_configured() {
    // The operator renamed the table by hand and has no sessions: only the stored routes still
    // name `libera`.
    let home = Home::new(
        "[owner]\nidentities = [\"web:owner\"]\n[channel.web]\n\
         [channel.libera-chat]\ncomponent = \"irc\"\nunsandboxed = true\n",
    )
    .await;
    seed_routes(&home, "libera").await;
    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert_eq!(report.rows.routes, 2);
    assert!(!report.config_table);
    assert_eq!(
        route_channels(&home).await[0].as_deref(),
        Some("libera-chat")
    );
}

#[tokio::test]
async fn a_failing_rename_leaves_the_stored_routes_where_they_were() {
    let home = Home::populated().await;
    seed_routes(&home, "libera").await;
    let before = route_channels(&home).await;
    // `doozers.toml` is rewritten last, after the database rows (routes included) were updated in
    // the transaction; a read-only data root makes that write fail.
    fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
    let writable_anyway = fs::File::create(home.path("probe")).is_ok();
    if writable_anyway {
        // Running as root: permissions don't stop us, so this failure can't be provoked.
        fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let err = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap_err();
    fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(err, RenameError::Failed { .. }), "{err}");
    assert_eq!(route_channels(&home).await, before);
    assert_eq!(home.rows().await["libera"].sessions, 2);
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

    // The channel's group memory in the trash stays where it is; the live agent's moves.
    home.rename(Kind::Channel, "libera", "oftc").await.unwrap();
    assert!(trashed.join("groups/libera/%23giles/MEMORY.md").is_file());
    assert!(!trashed.join("groups/oftc").exists());

    // Nothing in `agents/` at all is fine too.
    fs::remove_dir_all(home.path("agents")).unwrap();
    home.rename(Kind::Channel, "web", "chat").await.unwrap();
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

#[tokio::test]
async fn renaming_a_channel_keeps_the_workspaces_of_its_conversations_attached() {
    let home = Home::populated().await;
    seed_workspace(&home, "docker", "libera").await;

    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert_eq!(report.rows.workspaces, 1);
    let owner = doozers_store::WorkspaceOwner::Conversation {
        agent: AgentId::new("jeeves").unwrap(),
        channel: "libera-chat".to_owned(),
        conversation: ConversationId::new("#giles").unwrap(),
        user: Some(UserId::new("owner").unwrap()),
    };
    let current = home.store.workspace_current(&owner).await.unwrap().unwrap();
    assert_eq!(current.environment, "docker");
}

#[tokio::test]
async fn a_table_renamed_by_hand_gets_its_data_moved() {
    // doozers.toml already says `libera-chat`.
    let hand_edited = DOOZERS_TOML
        .replace("libera", "libera-chat")
        .replace("irc.libera-chat.chat", "irc.libera.chat")
        .replace("irc:libera-chat:", "irc:libera:");
    let home = Home::new(&hand_edited).await;
    home.write("agents/jeeves/agent.toml", JEEVES);
    home.write("data/channel/libera/state.json", "{}");
    home.seed("libera", "ollama").await;

    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert!(!report.config_table);
    assert_eq!(report.legacy_routes, 0);
    assert_eq!(home.read("doozers.toml"), hand_edited);
    assert!(home.path("data/channel/libera-chat/state.json").is_file());
    assert_eq!(home.rows().await["libera-chat"].sessions, 2);
    home.load();
}

#[tokio::test]
async fn a_rename_that_stopped_part_way_can_be_run_again() {
    // The first attempt rewrote doozers.toml and moved the plugin directory, then died before the
    // other directory and the database commit.
    let home = Home::populated().await;
    home.write(
        "doozers.toml",
        &DOOZERS_TOML
            .replace("[channel.libera]", "[channel.libera-chat]")
            .replace("channel = \"libera\"", "channel = \"libera-chat\""),
    );
    fs::rename(
        home.path("data/channel/libera"),
        home.path("data/channel/libera-chat"),
    )
    .unwrap();
    home.rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert!(home.path("data/channel/libera-chat/state.json").is_file());
    assert!(home.path("agents/jeeves/groups/libera-chat").is_dir());
    assert_eq!(home.rows().await["libera-chat"].sessions, 2);
    home.load();
}

/// An interrupted rename is finished when `old` has since been configured as another kind: the
/// rows and directories of the channel are the channel's, whatever a provider `libera` is.
#[tokio::test]
async fn an_interrupted_rename_is_finished_when_the_old_name_is_now_another_kind() {
    let home = Home::populated().await;
    home.write(
        "doozers.toml",
        &DOOZERS_TOML
            .replace("[channel.libera]", "[channel.libera-chat]")
            .replace("channel = \"libera\"", "channel = \"libera-chat\"")
            .replace(
                "[provider.anthropic]",
                "[provider.anthropic]\n\n[provider.libera]",
            ),
    );
    fs::rename(
        home.path("data/channel/libera"),
        home.path("data/channel/libera-chat"),
    )
    .unwrap();

    home.rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();

    assert!(home.path("data/channel/libera-chat/state.json").is_file());
    assert!(home.path("agents/jeeves/groups/libera-chat").is_dir());
    assert!(!home.path("agents/jeeves/groups/libera").exists());
    assert_eq!(home.rows().await["libera-chat"].sessions, 2);
    assert!(!home.rows().await.contains_key("libera"));
}

#[tokio::test]
async fn an_instance_without_data_is_just_renamed_in_the_config() {
    let home = Home::new(DOOZERS_TOML).await;
    home.write("agents/jeeves/agent.toml", JEEVES);
    let report = home.rename(Kind::Channel, "web", "chat").await.unwrap();
    assert!(report.moved.is_empty());
    assert_eq!(report.rows.total(), 0);
    assert!(home.read("doozers.toml").contains("[channel.chat]"));
    assert!(home.read("doozers.toml").contains("channel = \"chat\""));
}

#[tokio::test]
async fn renaming_keeps_the_component_an_instance_was_named_after() {
    // `[channel.web]` names no `component`, so it runs the component called `web` only because of
    // its own name.
    let home = Home::new(DOOZERS_TOML).await;
    home.write("agents/jeeves/agent.toml", JEEVES);
    home.rename(Kind::Channel, "web", "chat").await.unwrap();

    let config = home.load();
    let chat = &config.channels["chat"];
    assert_eq!(chat.component, "web");
    assert!(
        matches!(chat.runtime, crate::config::ChannelRuntime::BuiltIn),
        "{:?}",
        chat.runtime
    );
    assert!(
        home.read("doozers.toml")
            .contains("[channel.chat]\ncomponent = \"web\"\n")
    );
}

/// Runs a rename that must be refused and checks that it changed nothing.
async fn refused(home: &Home, kind: Kind, old: &str, new: &str) -> RenameError {
    let before = home.snapshot().await;
    let err = home.rename(kind, old, new).await.unwrap_err();
    assert_eq!(home.snapshot().await, before, "{err}");
    err
}

#[tokio::test]
async fn bad_requests_are_refused_without_changing_anything() {
    let home = Home::populated().await;

    for name in ["", "a b", "a/b", "..", "a_b", "é"] {
        let err = refused(&home, Kind::Channel, "libera", name).await;
        assert!(
            matches!(err, RenameError::InvalidName { .. }),
            "{name:?}: {err}"
        );
        let err = refused(&home, Kind::Channel, name, "fresh").await;
        assert!(
            matches!(err, RenameError::InvalidName { .. }),
            "{name:?}: {err}"
        );
    }

    let err = refused(&home, Kind::Channel, "libera", "libera").await;
    assert!(matches!(err, RenameError::SameName { .. }), "{err}");
    let err = refused(&home, Kind::Channel, "libera", "Libera").await;
    assert!(matches!(err, RenameError::SameName { .. }), "{err}");

    let err = refused(&home, Kind::Channel, "nothing", "fresh").await;
    assert!(matches!(err, RenameError::UnknownInstance { .. }), "{err}");
    assert!(
        err.to_string().contains("no channel named \"nothing\""),
        "{err}"
    );

    // Both configured: never a merge.
    let err = refused(&home, Kind::Channel, "libera", "web").await;
    assert!(matches!(err, RenameError::BothConfigured { .. }), "{err}");

    // A new name that is another configured instance of the kind in a different case.
    let err = refused(&home, Kind::Channel, "libera", "WEB").await;
    assert!(matches!(err, RenameError::CaseCollision { .. }), "{err}");
}

/// Each kind has its own names: a name that only another kind has in `doozers.toml` is not an
/// instance of the command's kind.
#[tokio::test]
async fn a_name_only_another_kind_has_is_an_unknown_instance() {
    let home = Home::populated().await;

    for (kind, old) in [
        (Kind::Environment, "libera"),
        (Kind::Channel, "ollama"),
        (Kind::Environment, "ollama"),
        (Kind::Channel, "github"),
    ] {
        let err = refused(&home, kind, old, "fresh").await;
        assert!(
            matches!(&err, RenameError::UnknownInstance { kind: found, .. } if *found == kind),
            "{kind} {old}: {err}"
        );
    }
}

/// The error says what the name lacks for the command's kind. When another kind has the name in
/// `doozers.toml`, it points at that kind's command.
#[tokio::test]
async fn an_unknown_instance_says_where_the_name_is_configured() {
    let home = Home::populated().await;

    let message = refused(&home, Kind::Environment, "libera", "fresh")
        .await
        .to_string();
    assert!(
        message.starts_with(
            "no environment named \"libera\": doozers.toml has no `[environment.libera]` table and \
             there is no environment data under that name (no database rows, no directory under \
             data/environment/)"
        ),
        "{message}"
    );
    assert!(
        message.ends_with("(doozers.toml has `[channel.libera]`; use `doozers channel rename`)"),
        "{message}"
    );

    let message = refused(&home, Kind::Channel, "nothing", "fresh")
        .await
        .to_string();
    assert_eq!(
        message,
        "no channel named \"nothing\": doozers.toml has no `[channel.nothing]` table and there is no \
         channel data under that name (no database rows or routes, no directory under \
         data/channel/ or agents/*/groups/)"
    );

    // A provider with the name has no command to point at.
    let home = Home::new(&format!("{DOOZERS_TOML}\n[provider.libera]\n")).await;
    let message = refused(&home, Kind::Environment, "libera", "fresh")
        .await
        .to_string();
    assert!(
        message.ends_with("(doozers.toml has `[channel.libera]`; use `doozers channel rename`)"),
        "{message}"
    );
}

/// A channel rename or an environment rename of a name that a provider shares moves that kind's
/// table, rows, directories, files, and references, and nothing of the other two.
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

[[routes]]
channel = "aperture"
agent = "jeeves"
"##;
    const AGENT: &str = "models = [\"aperture/gpt\"]\n\
                         environments = [\"aperture\"]\n";
    async fn shared_home() -> Home {
        let home = Home::new(SHARED).await;
        home.write("agents/jeeves/agent.toml", AGENT);
        for kind in ["provider", "channel", "environment"] {
            home.write(&format!("data/{kind}/aperture/state"), kind);
            home.write(&format!("run/pids/{kind}/aperture.pid"), "123\n");
            home.write(&format!("cache/describe/{kind}/aperture.json"), "{}");
        }
        home.write("agents/jeeves/groups/aperture/chat/MEMORY.md", "quiet");
        home.seed("aperture", "aperture").await;
        home
    }
    async fn channel_sessions(home: &Home, name: &str) -> u64 {
        home.store.instance_rows(Kind::Channel).await.unwrap()[name].sessions
    }

    // The channel.
    let home = shared_home().await;
    let report = home
        .rename(Kind::Channel, "aperture", "chat")
        .await
        .unwrap();
    assert_eq!(report.legacy_routes, 1);
    let doozers = home.read("doozers.toml");
    assert!(doozers.contains("[provider.aperture]"), "{doozers}");
    assert!(doozers.contains("[channel.chat]"), "{doozers}");
    assert!(doozers.contains("[environment.aperture]"), "{doozers}");
    // Agents don't name a channel.
    assert_eq!(home.read("agents/jeeves/agent.toml"), AGENT);
    assert_eq!(home.read("data/channel/chat/state"), "channel");
    assert_eq!(home.read("data/provider/aperture/state"), "provider");
    assert_eq!(home.read("data/environment/aperture/state"), "environment");
    assert!(home.path("run/pids/channel/chat.pid").is_file());
    assert!(home.path("run/pids/provider/aperture.pid").is_file());
    assert!(home.path("run/pids/environment/aperture.pid").is_file());
    assert!(home.path("cache/describe/channel/chat.json").is_file());
    assert!(home.path("cache/describe/provider/aperture.json").is_file());
    assert!(
        home.path("cache/describe/environment/aperture.json")
            .is_file()
    );
    assert!(home.path("agents/jeeves/groups/chat").is_dir());
    assert!(!home.path("agents/jeeves/groups/aperture").exists());
    assert_eq!(channel_sessions(&home, "chat").await, 2);
    let usage = home.store.instance_rows(Kind::Provider).await.unwrap();
    assert_eq!(usage["aperture"].usage, 1);
    let config = home.load();
    assert!(config.providers.contains_key("aperture"));
    assert!(config.channels.contains_key("chat"));
    assert!(config.environments.contains_key("aperture"));

    // The environment.
    let home = shared_home().await;
    home.rename(Kind::Environment, "aperture", "sandbox")
        .await
        .unwrap();
    let doozers = home.read("doozers.toml");
    assert!(doozers.contains("[provider.aperture]"), "{doozers}");
    assert!(doozers.contains("[channel.aperture]"), "{doozers}");
    assert!(doozers.contains("[environment.sandbox]"), "{doozers}");
    assert!(doozers.contains("channel = \"aperture\""), "{doozers}");
    // Only the environments list is the environment's.
    assert_eq!(
        home.read("agents/jeeves/agent.toml"),
        AGENT.replace(
            "environments = [\"aperture\"]",
            "environments = [\"sandbox\"]"
        )
    );
    assert_eq!(home.read("data/environment/sandbox/state"), "environment");
    assert_eq!(home.read("data/provider/aperture/state"), "provider");
    assert_eq!(home.read("data/channel/aperture/state"), "channel");
    assert!(home.path("run/pids/environment/sandbox.pid").is_file());
    assert!(home.path("run/pids/provider/aperture.pid").is_file());
    assert!(home.path("run/pids/channel/aperture.pid").is_file());
    assert!(
        home.path("cache/describe/environment/sandbox.json")
            .is_file()
    );
    assert!(home.path("cache/describe/channel/aperture.json").is_file());
    assert!(home.path("agents/jeeves/groups/aperture").is_dir());
    assert_eq!(channel_sessions(&home, "aperture").await, 2);
    let usage = home.store.instance_rows(Kind::Provider).await.unwrap();
    assert_eq!(usage["aperture"].usage, 1);
    let config = home.load();
    assert!(config.providers.contains_key("aperture"));
    assert!(config.channels.contains_key("aperture"));
    assert!(config.environments.contains_key("sandbox"));
}

/// Data a removed instance left behind is moved by the command of its kind, whatever another
/// kind has made of the name since: only that kind's table, rows and directories are looked at.
#[tokio::test]
async fn left_behind_data_follows_the_kind_of_the_command_not_the_name() {
    let by_hand = "[owner]\nidentities = [\"web:owner\"]\n[provider.libera]\n\
                   [channel.libera-chat]\ncomponent = \"irc\"\nunsandboxed = true\n";
    let home = Home::new(by_hand).await;
    home.write("data/channel/libera/state.json", "{\"cursor\": 7}");
    home.seed("libera", "anthropic").await;

    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();

    assert_eq!(report.kind, Kind::Channel);
    assert!(!report.config_table);
    assert_eq!(report.rows.sessions, 2);
    assert_eq!(home.rows().await["libera-chat"].sessions, 2);
    assert!(home.path("data/channel/libera-chat/state.json").is_file());
    assert_eq!(home.read("doozers.toml"), by_hand);
}

/// Left-behind data can't move to a name that only another kind's table has: the new name has to
/// be configured as the kind.
#[tokio::test]
async fn left_behind_data_cannot_move_to_a_name_only_another_kind_has() {
    let home = Home::new(
        "[owner]\nidentities = [\"web:owner\"]\n[provider.libera-chat]\ncomponent = \"openai\"\n",
    )
    .await;
    home.write("data/channel/libera/state.json", "{}");

    let err = refused(&home, Kind::Channel, "libera", "libera-chat").await;
    assert!(
        matches!(
            &err,
            RenameError::NotConfigured {
                kind: Kind::Channel,
                ..
            }
        ),
        "{err}"
    );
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
    let secrets = seed_credentials(&home, Kind::Channel, "libera").await;
    seed_credentials(&home, Kind::Environment, "docker").await;
    // Another plugin's, and the other kind's of the same name, stay.
    home.store
        .plugin_set(Kind::Environment, "libera", "{}", Timestamp::now())
        .await
        .unwrap();

    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert!(report.plugin_credentials);
    assert!(
        home.store
            .plugin(Kind::Channel, "libera")
            .await
            .unwrap()
            .is_none()
    );
    let moved = home
        .store
        .plugin(Kind::Channel, "libera-chat")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.connection, r#"{"auth":"bearer"}"#);
    assert!(
        home.store
            .plugin(Kind::Environment, "libera")
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        secret_paths(&secrets).await,
        [
            "plugins/channel/libera-chat/bearer-token",
            "plugins/environment/docker/bearer-token"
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
            "plugins/channel/libera-chat/bearer-token",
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
    let secrets = seed_credentials(&home, Kind::Channel, "libera").await;
    // `doozers.toml` is rewritten after the credentials moved; a read-only data root makes that
    // fail.
    fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o500)).unwrap();
    if fs::File::create(home.path("probe")).is_ok() {
        fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        return;
    }
    let err = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap_err();
    fs::set_permissions(home.dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(err, RenameError::Failed { .. }), "{err}");
    assert!(
        home.store
            .plugin(Kind::Channel, "libera")
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        home.store
            .plugin(Kind::Channel, "libera-chat")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        secret_paths(&secrets).await,
        ["plugins/channel/libera/bearer-token"]
    );
}

#[tokio::test]
async fn a_rename_never_merges_two_plugins_credentials() {
    let home = Home::populated().await;
    seed_credentials(&home, Kind::Channel, "libera").await;
    home.store
        .plugin_set(Kind::Channel, "libera-chat", "{}", Timestamp::now())
        .await
        .unwrap();
    let err = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("connection credentials"), "{err}");
    assert!(
        home.store
            .plugin(Kind::Channel, "libera")
            .await
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn a_new_name_that_already_has_data_is_refused() {
    let home = Home::populated().await;
    // Database rows under the new name, from an instance that was removed.
    home.seed("old-irc", "other-provider").await;
    let err = refused(&home, Kind::Channel, "libera", "old-irc").await;
    assert!(
        matches!(&err, RenameError::NewHasData { what, .. } if what.contains("sessions")),
        "{err}"
    );
    assert!(err.to_string().contains("never merges"), "{err}");

    // Only a directory under the new name.
    home.write("data/channel/leftover/x", "1");
    let err = refused(&home, Kind::Channel, "libera", "leftover").await;
    assert!(
        matches!(&err, RenameError::NewHasData { what, .. } if what.contains("leftover")),
        "{err}"
    );
    home.write("agents/jeeves/groups/leftover2/c/MEMORY.md", "1");
    let err = refused(&home, Kind::Channel, "libera", "leftover2").await;
    assert!(matches!(err, RenameError::NewHasData { .. }), "{err}");
}

#[tokio::test]
async fn a_directory_at_the_target_of_a_move_is_refused() {
    // `libera` is mid-way through a previous rename (rows still old), but this time the same
    // directory exists on both sides: moving would overwrite or merge.
    let home = Home::populated().await;
    home.write("data/channel/libera-chat/other.json", "{}");
    let err = refused(&home, Kind::Channel, "libera", "libera-chat").await;
    assert!(matches!(err, RenameError::NewHasData { .. }), "{err}");
}

#[tokio::test]
async fn directories_of_an_unrelated_instance_are_not_taken_over() {
    // `libera` has rows and is still configured, so it isn't mid-way through a rename: a
    // directory called `libera-chat` is somebody else's (a removed instance's group memory).
    let home = Home::populated().await;
    home.write("agents/bunter/groups/libera-chat/c/MEMORY.md", "not yours");
    let err = refused(&home, Kind::Channel, "libera", "libera-chat").await;
    assert!(
        matches!(&err, RenameError::NewHasData { what, .. } if what.contains("libera-chat")),
        "{err}"
    );
    assert!(
        home.path("agents/bunter/groups/libera-chat/c/MEMORY.md")
            .is_file()
    );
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
    home.write("data/channel/gone/x", "1");
    let err = refused(&home, Kind::Channel, "gone", "fresh").await;
    assert!(matches!(err, RenameError::NotConfigured { .. }), "{err}");
    assert!(err.to_string().contains("[channel.fresh]"), "{err}");
}

#[tokio::test]
async fn a_missing_or_broken_doozers_toml_is_refused() {
    let home = Home::populated().await;
    home.write("doozers.toml", "[channel.libera");
    let err = refused(&home, Kind::Channel, "libera", "libera-chat").await;
    assert!(matches!(err, RenameError::Edit { .. }), "{err}");
    assert!(err.to_string().contains("doozers.toml"), "{err}");

    fs::remove_file(home.path("doozers.toml")).unwrap();
    let err = refused(&home, Kind::Channel, "libera", "libera-chat").await;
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
            "[channel.libera]",
            "[channel.\"libera\"]\n[channel.libera.extra]",
        ),
    );
    // Quoted keys are fine and must still rename; the check is about the result, not the form.
    let report = home
        .rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();
    assert!(report.config_table);
    assert!(
        home.read("doozers.toml")
            .contains("[channel.libera-chat.extra]")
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
        routes: 0,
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

/// The agents' memory databases (`agents/<agent>/memory.db`): a group's channel instance is its id
/// there, so a rename doesn't touch them and the groups follow the new name.
mod memory {
    use doozers_store::{
        Memory, MemoryId, MemoryOwner, MemoryStore, MemoryViewer, NewMemory, OpenOptions,
    };

    use super::*;

    /// What `seed_memories` wrote.
    struct Seeded {
        /// jeeves: a private group memory of `libera` `#giles`, and a shared one that group wrote.
        jeeves_group: Memory,
        jeeves_shared_by_group: Memory,
        /// jeeves: a user's private memory, and a group memory of the instance `web`.
        jeeves_user: Memory,
        jeeves_web: Memory,
        /// bunter: a private group memory of `libera` `nick`, and a shared memory of the owner.
        bunter_group: Memory,
        bunter_shared: Memory,
    }

    fn group(instance: &str, conversation: &str, can_write_shared: bool) -> MemoryViewer {
        MemoryViewer::new(
            MemoryOwner::Group {
                instance: instance.to_owned(),
                conversation: ConversationId::new(conversation).unwrap(),
            },
            can_write_shared,
        )
    }

    fn user(name: &str) -> MemoryViewer {
        MemoryViewer::new(MemoryOwner::User(UserId::new(name).unwrap()), true)
    }

    async fn open_db(home: &Home, path: PathBuf) -> MemoryStore {
        MemoryStore::open(path, OpenOptions::new(), &home.store)
            .await
            .unwrap()
    }

    async fn remember(
        store: &MemoryStore,
        viewer: &MemoryViewer,
        shared: bool,
        content: &str,
    ) -> Memory {
        let new = NewMemory {
            content: content.to_owned(),
            core: false,
            shared,
            source_session: None,
        };
        let now = jiff::Timestamp::from_second(1_800_000_000).unwrap();
        store.add(viewer, new, 2200, now).await.unwrap()
    }

    /// Whether `viewer` can read memory `id` of the database at `path`.
    async fn sees(home: &Home, path: PathBuf, viewer: &MemoryViewer, id: MemoryId) -> bool {
        open_db(home, path).await.get(viewer, id).await.is_ok()
    }

    /// `jeeves` and `bunter` each get a memory database with group memories on `libera`, and
    /// memories a rename must leave alone.
    async fn seed_memories(home: &Home) -> Seeded {
        let jeeves = open_db(home, home.path("agents/jeeves/memory.db")).await;
        let bunter = open_db(home, home.path("agents/bunter/memory.db")).await;
        Seeded {
            jeeves_group: remember(&jeeves, &group("libera", "#giles", false), false, "quiet")
                .await,
            jeeves_shared_by_group: remember(
                &jeeves,
                &group("libera", "#giles", true),
                true,
                "said on irc",
            )
            .await,
            jeeves_user: remember(&jeeves, &user("owner"), false, "likes tea").await,
            jeeves_web: remember(&jeeves, &group("web", "chat-1", false), false, "on web").await,
            bunter_group: remember(&bunter, &group("libera", "nick", false), false, "dm-ish").await,
            bunter_shared: remember(&bunter, &user("owner"), true, "for everyone").await,
        }
    }

    fn db(home: &Home, agent: &str) -> PathBuf {
        home.path(&format!("agents/{agent}/memory.db"))
    }

    #[tokio::test]
    async fn group_memories_follow_the_instance_to_its_new_name_without_a_change_to_the_databases()
    {
        let home = Home::populated().await;
        let s = seed_memories(&home).await;
        let before = [db(&home, "jeeves"), db(&home, "bunter")].map(|path| rusqlite_dump(&path));

        home.rename(Kind::Channel, "libera", "oftc").await.unwrap();
        // The memory databases weren't written: their group owners are ids.
        let after = [db(&home, "jeeves"), db(&home, "bunter")].map(|path| rusqlite_dump(&path));
        assert_eq!(before, after);

        let jeeves = db(&home, "jeeves");
        let (new_name, old_name) = (
            group("oftc", "#giles", false),
            group("libera", "#giles", false),
        );
        for id in [s.jeeves_group.id, s.jeeves_shared_by_group.id] {
            assert!(sees(&home, jeeves.clone(), &new_name, id).await);
        }
        // The private one isn't visible to the old name any more; the shared one still is.
        assert!(!sees(&home, jeeves.clone(), &old_name, s.jeeves_group.id).await);
        assert!(
            sees(
                &home,
                jeeves.clone(),
                &old_name,
                s.jeeves_shared_by_group.id
            )
            .await
        );
        let author = open_db(&home, jeeves.clone())
            .await
            .get(&user("owner"), s.jeeves_shared_by_group.id)
            .await
            .unwrap()
            .owner;
        assert_eq!(
            author,
            MemoryOwner::Group {
                instance: "oftc".to_owned(),
                conversation: ConversationId::new("#giles").unwrap(),
            }
        );
        let bunter = db(&home, "bunter");
        assert!(
            sees(
                &home,
                bunter.clone(),
                &group("oftc", "nick", false),
                s.bunter_group.id
            )
            .await
        );
        assert!(
            !sees(
                &home,
                bunter.clone(),
                &group("libera", "nick", false),
                s.bunter_group.id
            )
            .await
        );

        // Memories of a user, of the instance `web`, and shared ones are as they were.
        assert_eq!(
            open_db(&home, jeeves.clone())
                .await
                .get(&user("owner"), s.jeeves_user.id)
                .await
                .unwrap(),
            s.jeeves_user
        );
        assert_eq!(
            open_db(&home, jeeves.clone())
                .await
                .get(&group("web", "chat-1", false), s.jeeves_web.id)
                .await
                .unwrap(),
            s.jeeves_web
        );
        assert_eq!(
            open_db(&home, bunter)
                .await
                .get(&group("elsewhere", "x", false), s.bunter_shared.id)
                .await
                .unwrap(),
            s.bunter_shared
        );
        // The rows and the group directories still move as before.
        assert_eq!(home.rows().await["oftc"].sessions, 2);
        assert!(
            home.path("agents/jeeves/groups/oftc/%23giles/MEMORY.md")
                .is_file()
        );
    }

    /// The `memories` rows of the database at `path`, as text.
    fn rusqlite_dump(path: &Path) -> Vec<String> {
        let conn = rusqlite::Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id || '|' || owner_kind || '|' || coalesce(owner_instance, '') || '|' ||
                        coalesce(owner_conversation, '') || '|' || updated_at
                 FROM memories ORDER BY id",
            )
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[tokio::test]
    async fn a_removed_agents_memory_database_in_the_trash_follows_the_rename_too() {
        let home = Home::populated().await;
        let s = seed_memories(&home).await;
        let trashed = home.path("trash/agents/jeeves-20261024T120000Z");
        fs::create_dir_all(trashed.parent().unwrap()).unwrap();
        fs::rename(home.path("agents/jeeves"), &trashed).unwrap();

        home.rename(Kind::Channel, "libera", "oftc").await.unwrap();
        // Restoring the agent restores its groups under the instance's new name.
        let trashed_db = trashed.join("memory.db");
        assert!(
            sees(
                &home,
                trashed_db.clone(),
                &group("oftc", "#giles", false),
                s.jeeves_group.id
            )
            .await
        );
        assert!(
            !sees(
                &home,
                trashed_db,
                &group("libera", "#giles", false),
                s.jeeves_group.id
            )
            .await
        );
    }

    #[tokio::test]
    async fn a_rename_creates_no_memory_database() {
        let home = Home::populated().await;
        home.rename(Kind::Channel, "libera", "oftc").await.unwrap();
        for agent in ["jeeves", "bunter"] {
            assert!(!db(&home, agent).exists(), "{agent}");
        }
    }

    /// A memory database as an older release left it: group owners are names.
    fn write_version_1_database(path: &Path, instance: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(include_str!(
            "../../../doozers-store/src/memory_migrations/0001_initial.sql"
        ))
        .unwrap();
        conn.execute(
            "INSERT INTO memories (content, owner_kind, owner_instance, owner_conversation,
                                   shared, core, created_at, updated_at)
             VALUES ('topic is rust', 'group', ?1, '#giles', 0, 0, 1, 1)",
            [instance],
        )
        .unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
    }

    #[tokio::test]
    async fn a_database_from_before_ids_is_migrated_before_the_rename_so_its_groups_follow() {
        // Neither the core nor anything else has opened these since the upgrade, as when the
        // command runs first, and one of them is in the trash.
        let home = Home::populated().await;
        write_version_1_database(&db(&home, "jeeves"), "libera");
        let trashed = home.path("trash/agents/bunter-20261024T120000Z/memory.db");
        write_version_1_database(&trashed, "libera");

        home.rename(Kind::Channel, "libera", "libera-chat")
            .await
            .unwrap();

        for path in [db(&home, "jeeves"), trashed] {
            let found = open_db(&home, path)
                .await
                .list(&group("libera-chat", "#giles", false), 10)
                .await
                .unwrap();
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].content, "topic is rust");
            assert_eq!(
                found[0].owner,
                MemoryOwner::Group {
                    instance: "libera-chat".to_owned(),
                    conversation: ConversationId::new("#giles").unwrap(),
                }
            );
        }
    }

    #[tokio::test]
    async fn a_memory_database_that_cannot_be_opened_stops_the_rename_with_nothing_changed() {
        let home = Home::populated().await;
        home.write("agents/zed/memory.db", &"not a database. ".repeat(40));
        let err = home
            .rename(Kind::Channel, "libera", "oftc")
            .await
            .unwrap_err();
        assert!(matches!(err, RenameError::Store(_)), "{err}");
        assert_eq!(home.read("doozers.toml"), DOOZERS_TOML);
        assert_eq!(home.rows().await["libera"].sessions, 2);
    }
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

/// Per-instance state is keyed by kind: renaming a channel moves its own files and leaves a
/// toolset's or provider's files of the same name where they are.
#[tokio::test]
async fn a_rename_leaves_the_files_other_kinds_keep_under_the_same_name() {
    let home = Home::populated().await;
    home.write("data/toolset/libera/x", "1");
    home.write("data/provider/libera/y", "2");
    home.write("cache/describe/provider/libera.json", "{}");
    home.write("cache/toolsets/libera.json", "{}");
    home.write("run/pids/toolset/libera.pid", "9\n");

    home.rename(Kind::Channel, "libera", "libera-chat")
        .await
        .unwrap();

    assert!(home.path("data/channel/libera-chat/state.json").is_file());
    assert!(
        home.path("cache/describe/channel/libera-chat.json")
            .is_file()
    );
    assert!(home.path("run/pids/channel/libera-chat.pid").is_file());
    for kept in [
        "data/toolset/libera/x",
        "data/provider/libera/y",
        "cache/describe/provider/libera.json",
        "cache/toolsets/libera.json",
        "run/pids/toolset/libera.pid",
    ] {
        assert!(home.path(kept).is_file(), "{kept}");
    }
}

/// A group directory is a channel's, wherever it lives: an environment rename of the same name
/// leaves it, and the memories its group owns, alone.
#[tokio::test]
async fn an_environment_rename_leaves_the_groups_and_memories_of_a_channel_of_that_name() {
    use doozers_store::{MemoryOwner, MemoryViewer};

    let home = docker_home().await;
    home.write("agents/jeeves/groups/docker/c/MEMORY.md", "left behind");
    let db = home.path("agents/jeeves/memory.db");
    let viewer = MemoryViewer::new(
        MemoryOwner::Group {
            instance: "docker".to_owned(),
            conversation: ConversationId::new("c").unwrap(),
        },
        false,
    );
    let memories = doozers_store::MemoryStore::open(
        db.clone(),
        doozers_store::OpenOptions::new(),
        &home.store,
    )
    .await
    .unwrap();
    let new = doozers_store::NewMemory {
        content: "left behind".to_owned(),
        core: false,
        shared: false,
        source_session: None,
    };
    let now = jiff::Timestamp::from_second(1_800_000_000).unwrap();
    let memory = memories.add(&viewer, new, 2200, now).await.unwrap();
    drop(memories);

    let report = home
        .rename(Kind::Environment, "docker", "local")
        .await
        .unwrap();

    assert_eq!(report.kind, Kind::Environment);
    assert!(
        home.path("agents/jeeves/groups/docker/c/MEMORY.md")
            .is_file()
    );
    assert!(!home.path("agents/jeeves/groups/local").exists());
    let owner =
        doozers_store::MemoryStore::open(db, doozers_store::OpenOptions::new(), &home.store)
            .await
            .unwrap()
            .get(&viewer, memory.id)
            .await
            .unwrap()
            .owner;
    assert_eq!(
        owner,
        MemoryOwner::Group {
            instance: "docker".to_owned(),
            conversation: ConversationId::new("c").unwrap(),
        }
    );
}

/// A group directory under the new name belongs to a channel of that name, not to the environment
/// being renamed to it.
#[tokio::test]
async fn a_group_directory_of_the_new_name_does_not_stop_an_environment_rename() {
    let home = docker_home().await;
    home.write("data/environment/docker/state.json", "{}");
    home.write("agents/x/groups/local-env/c/MEMORY.md", "a channel's");

    let report = home
        .rename(Kind::Environment, "docker", "local-env")
        .await
        .unwrap();
    assert_eq!(report.kind, Kind::Environment);

    assert!(home.path("agents/x/groups/local-env/c/MEMORY.md").is_file());
    assert!(home.path("data/environment/local-env/state.json").is_file());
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
